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
//! extraction as `run` (the old source has none and never calls it). Everything else —
//! the compositor, windows, transport, graphics and layout — is a fake whose
//! refusals we repeat on demand. In particular disposing a compositor
//! invalidates every window id it owned, so a retained assistant id cannot
//! survive a compositor disposal unnoticed.
#![allow(dead_code)]
use std::cell::{RefCell, UnsafeCell};

// `$crate::` is required: a bare function name in a macro_rules! body resolves
// where the macro is *used* (inside guest_test/desktop), not where it is defined.
#[macro_export]
macro_rules! kprintln { ($($arg:tt)*) => {{
    let msg = ::std::format!($($arg)*);
    if msg == "[DESKTOP:READY]" { $crate::record("ready"); }
    if msg.starts_with("[TEST:") { $crate::record_test_line(msg); }
}} }

#[derive(Default)]
struct Machine {
    log: Vec<&'static str>,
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
    fail_window: u32,
    fail_dispose: bool,
    creations: u32,
    fail_create: u32,
    presents: u32,
    transfer_on: u32,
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
pub struct Screen { width: usize, height: usize }
pub enum WindowKind { Panel }
mod graphics {
    pub fn descriptor() -> Option<super::Screen> {
        if super::machine(|m| m.no_gop) { return None; }
        super::wm::dimensions()
    }
}
mod mm { pub mod heap {
    pub fn size_bytes() -> usize { 8 << 20 }
    pub fn peak_used_bytes() -> usize { 0 }
    pub fn used_bytes() -> usize {
        if super::super::machine(|m| m.low_heap) { size_bytes() } else { 0 }
    }
} }
mod layout {
    pub const BAR_TITLE: &str = "bar";
    pub const TERM_TITLE: &str = "term";
    pub const INFO_TITLE: &str = "info";
    pub struct Layout { pub bar: (), pub terminal: (), pub info: (), pub cell: u32 }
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
    pub fn dimensions() -> Option<Screen> { Some(Screen { width: 1024, height: 768 }) }
    pub fn screen() -> Option<Screen> { record("screen"); if machine(|m| m.no_screen) { None } else { dimensions() } }
    pub fn set_theme(_: ()) { record("theme"); }
    pub fn set_wallpaper(_: ()) { record("wallpaper"); }
    pub fn create_window_with(t: &str, r: (), _: WindowKind) -> Result<WinId,()> { create_window(t,r) }
    pub fn create_window(_: &str, _: ()) -> Result<WinId,()> {
        record("create");
        machine(|m| {
            m.creations += 1;
            if m.fail_create == m.creations { Err(()) }
            else { m.live.push(m.creations); Ok(WinId(m.creations)) }
        })
    }
    pub fn focus(_: WinId) { record("focus"); }
    pub fn set_cursor_visible(_: bool) { record("cursor"); }
    pub fn set_pointer(_: i32, _: i32) { record("pointer"); }
    pub fn damage_all() { record("damage"); }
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
        machine(|m| { m.presents += 1; if m.presents == m.transfer_on { 1024 * 768 } else { 0 } })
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
    pub fn begin() {
        super::record("fb_begin");
    }
    /// The production `input::arm_shell` rule: the full-screen console starts
    /// only when the session is not running AND its record says the screen has
    /// no owner. `xtask`'s source guard pins the kernel branch to this shape;
    /// this fixture cannot compile the kernel's `input::fb` at all.
    pub fn arm_shell(running: bool, takeover_allowed: bool) -> &'static str {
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
        wm::create_window(name, ()).map_err(|_| "the smoke window refused")?;
        Ok("smoke=ok")
    }
    fn assistant_body(name: &str, _width: usize, _height: usize) -> Result<&'static str, &'static str> {
        crate::machine(|m| m.body_count += 1);
        if crate::machine(|m| m.fail_check) == 2 { return Err("the assistant check refused"); }
        let _ = name;
        crate::assistant_window::open_deferred(()).ok_or("the assistant window refused")?;
        Ok("assistant=ok")
    }
    fn bridge_body(name: &str, _width: usize, _height: usize) -> Result<&'static str, &'static str> {
        crate::machine(|m| m.body_count += 1);
        if crate::machine(|m| m.fail_check) == 3 { return Err("the bridge check refused"); }
        wm::create_window(name, ()).map_err(|_| "the bridge window refused")?;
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
pub mod assistant_window {
    use super::*;
    struct State { win: WinId }
    static STATE: Slot<Option<State>> = Slot(UnsafeCell::new(None));
    fn state() -> Option<&'static mut State> { unsafe { (*STATE.0.get()).as_mut() } }
    pub fn reset() { unsafe { *STATE.0.get() = None; } }
    pub fn win() -> Option<WinId> { state().map(|s| s.win) }
    pub fn retained() -> bool { state().is_some() }
    pub fn retained_id() -> Option<WinId> { state().map(|s| s.win) }
    pub fn open_deferred(_: ()) -> Option<WinId> {
        let win = wm::create_window("assistant", ()).ok()?;
        unsafe { *STATE.0.get() = Some(State {win}); }
        Some(win)
    }
    pub fn created_by_last_open() -> bool { true }
    pub fn start_transport() {
        // Match the real window: no assistant state means no bridge start, and
        // a refused bridge start does not undo an already committed desktop.
        if state().is_some() { super::llm_bridge_glue::start_transport(); }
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
    fn rect(_: ()) {}
    fn assistant_rect(_: &layout::Layout) -> Option<()> { Some(()) }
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
        include!(env!("AIOS_FB_STATE_PATH"));
    }
}

// The runner extracts the kernel's arm_shell verbatim. Only the I/O endpoints
// here are stand-ins. Record every call, including duplicate console starts.
mod shell_wiring {
    mod i8042 { pub fn arm_shell() { crate::record("kbd"); } }
    mod fb { pub fn begin() { crate::record("framebuffer"); } }
    mod mirror { pub fn arm() { crate::record("mirror"); } }
    include!(env!("AIOS_ARM_PATH"));
}

// The console's stop, at the absolute path the extracted reconcile names. The
// visibility mirrors the kernel's: `fb` is a private module of `input`, so the
// only reachable way to stop the console is the wrapper — a privacy error in
// the kernel cannot hide behind a fixture that made the module public.
mod input {
    mod fb {
        pub fn stop() {
            crate::record("fb_stop");
        }
    }
    pub(crate) fn stop_console() {
        fb::stop();
    }
}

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
        input::arm_shell(desktop::running(), desktop::fb_takeover_allowed()),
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
        input::arm_shell(desktop::running(), desktop::fb_takeover_allowed()),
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
        input::arm_shell(desktop::running(), desktop::fb_takeover_allowed()),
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
                input::arm_shell(desktop::running(), desktop::fb_takeover_allowed()),
                "serial"
            );
        } else {
            assert!(
                desktop::fb_takeover_allowed(),
                "no owner ever existed: fault {fault} may hand the screen to the console"
            );
            assert_eq!(
                input::arm_shell(desktop::running(), desktop::fb_takeover_allowed()),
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
        input::arm_shell(false, desktop::fb_takeover_allowed()),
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
        input::arm_shell(desktop::running(), desktop::fb_takeover_allowed()),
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
