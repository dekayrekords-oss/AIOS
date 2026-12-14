//! Host-only. The runner extracts the exact Attempt, rollback, boot and
//! dispose_window definitions at the pinned revision. Simulate external
//! resources so ownership conflicts and individual refusals are repeatable.
#![allow(dead_code)]
use std::cell::{RefCell, UnsafeCell};

#[macro_export]
macro_rules! kprintln { ($($arg:tt)*) => {{
    let msg = format!($($arg)*);
    if msg == "[DESKTOP:READY]" { record("ready"); }
}} }
#[derive(Default)]
struct Machine {
    log: Vec<&'static str>,
    destroyed: Vec<u32>,
    foreign: bool,
    no_screen: bool,
    fail_window: u32,
    fail_dispose: bool,
    creations: u32,
    fail_create: u32,
    presents: u32,
    transfer_on: u32,
}
thread_local! { static MACHINE: RefCell<Machine> = RefCell::new(Machine::default()); }
fn machine<T>(f: impl FnOnce(&mut Machine) -> T) -> T { MACHINE.with(|m| f(&mut m.borrow_mut())) }
fn record(event: &'static str) { machine(|m| m.log.push(event)); }

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
struct WinId(u32);
impl WinId { const INVALID: Self = Self(0); }
struct Screen { width: u32, height: u32 }
enum WindowKind { Panel }
mod graphics { pub fn descriptor() -> Option<super::Screen> { super::wm::dimensions() } }
mod mm { pub mod heap {
    pub fn size_bytes() -> usize { 8 << 20 }
    pub fn peak_used_bytes() -> usize { 0 }
    pub fn used_bytes() -> usize { 0 }
} }
mod layout {
    pub const BAR_TITLE: &str = "bar";
    pub const TERM_TITLE: &str = "term";
    pub const INFO_TITLE: &str = "info";
    pub struct Layout { pub bar: (), pub terminal: (), pub info: (), pub cell: u32 }
    pub fn compute(_:u32,_:u32) -> Option<Layout> {
        Some(Layout { bar: (), terminal: (), info: (), cell: 8 })
    }
}
mod info { pub fn read() {} }
mod wm {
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
            if m.fail_create == m.creations { Err(()) } else { Ok(WinId(m.creations)) }
        })
    }
    pub fn focus(_: WinId) { record("focus"); }
    pub fn set_cursor_visible(_: bool) { record("cursor"); }
    pub fn set_pointer(_: i32, _: i32) { record("pointer"); }
    pub fn damage_all() { record("damage"); }
    pub fn destroy_window(id: WinId) -> bool {
        record("destroy");
        machine(|m| { m.destroyed.push(id.0); id.0 != m.fail_window })
    }
    pub fn dispose_owned() -> Result<(),()> {
        record("dispose");
        machine(|m| if m.fail_dispose { Err(()) } else { Ok(()) })
    }
}
mod compositor {
    use super::*;
    pub fn init_from_graphics() -> Result<wm::Startup,()> {
        record("init");
        Ok(machine(|m| if m.foreign { wm::Startup::Existing } else { wm::Startup::New }))
    }
    pub fn present() -> usize {
        record("present");
        machine(|m| { m.presents += 1; if m.presents == m.transfer_on { 1024 * 768 } else { 0 } })
    }
}
// One private test in this standalone binary. Access the cells only on the
// test thread. Calls to boot never overlap references held by the harness.
struct Slot<T>(UnsafeCell<T>);
unsafe impl<T: Send> Sync for Slot<T> {}
mod assistant_window {
    use super::*;
    struct State { win: WinId }
    static STATE: Slot<Option<State>> = Slot(UnsafeCell::new(None));
    fn state() -> Option<&'static mut State> { unsafe { (*STATE.0.get()).as_mut() } }
    pub fn reset() { unsafe { *STATE.0.get() = None; } }
    pub fn retained() -> bool { state().is_some() }
    pub fn open_deferred(_: ()) -> Option<WinId> {
        let win = wm::create_window("assistant", ()).ok()?;
        unsafe { *STATE.0.get() = Some(State {win}); }
        Some(win)
    }
    pub fn created_by_last_open() -> bool { true }
    pub fn start_transport() { record("transport"); }
    include!(env!("AIOS_DISPOSE_PATH"));
}
mod desktop {
    use super::*;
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
        look: Model, win: Model, last_refresh: u64, last_data: (),
    }
    static SESSION: Slot<Option<Session>> = Slot(UnsafeCell::new(None));
    fn session() -> &'static mut Session { unsafe { (*SESSION.0.get()).as_mut().unwrap() } }
    pub fn reset() { unsafe { *SESSION.0.get() = Some(Session::default()); } }
    pub fn check_failed(incomplete: bool) {
        let s = session();
        assert!(!s.running);
        assert_eq!(s.rollback_incomplete, incomplete);
        assert_eq!([s.bar,s.term,s.info], [WinId::INVALID; 3]);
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
}

fn reset() {
    machine(|m| *m = Machine::default());
    desktop::reset();
    assistant_window::reset();
}
fn log() -> Vec<&'static str> { machine(|m| m.log.clone()) }

#[test]
fn first_frame_ownership_and_rollback_faults() {
    reset();
    machine(|m| m.foreign = true);
    assert!(!desktop::boot());
    assert_eq!(log(), ["init"]);
    desktop::check_failed(false);
    reset();
    machine(|m| m.no_screen = true);
    assert!(!desktop::boot());
    assert_eq!(log(), ["init", "screen", "dispose"]);
    desktop::check_failed(false);
    for n in 1..=3 {
        reset();
        machine(|m| m.fail_create = n);
        assert!(!desktop::boot());
        assert_eq!(machine(|m| m.destroyed.clone()), (1..n).rev().collect::<Vec<_>>());
        assert_eq!(log().last(), Some(&"dispose"));
        desktop::check_failed(false);
    }
    for fault in 0..=5 {
        reset();
        machine(|m| { m.fail_window = fault; m.fail_dispose = fault == 5; });
        assert!(!desktop::boot());
        assert_eq!(machine(|m| m.presents), 3);
        assert!(!log().contains(&"transport") && !log().contains(&"ready"));
        assert_eq!(machine(|m| m.destroyed.clone()), [4,3,2,1]);
        assert_eq!(assistant_window::retained(), fault == 4);
        desktop::check_failed(fault != 0);
        let before = log();
        machine(|m| { m.transfer_on = m.presents + 2; m.creations = 0; });
        if fault != 0 {
            assert!(!desktop::boot());
            assert_eq!(log(), before, "retry after failed cleanup {fault}");
        } else {
            assert!(desktop::boot());
            assert!(log().ends_with(&["present","present","ready","transport"]));
            let committed = log();
            assert!(desktop::boot());
            assert_eq!(log(), committed);
        }
    }
}
