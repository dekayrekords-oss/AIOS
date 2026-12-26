//! Host stand-ins for the `crate::` paths in `session.rs` and `assistant_window.rs`.
//!
//! Those files keep the guest paths. Compiled into this crate, `crate` is xtask,
//! so the unit tests re-export this module from the crate root. The rollback
//! fixture is a different crate and keeps its own stubs. None of this is linked
//! into the kernel.
//!
//! Host session tests call `boot` and `service`. The stand-ins below provide
//! deterministic clock, heap, scheduler and input services for those paths;
//! they do not exercise the corresponding kernel devices or scheduler.

// `session.rs` and `assistant_window.rs` call `crate::kprintln!`. Exporting
// the macro puts that path at this crate's root for the unit tests. The body
// records a line only while a host test captures it. The guest logger is a
// different crate.
#[macro_export]
macro_rules! kprintln {
    ($($arg:tt)*) => {{
        $crate::desktop_host::captured_logs::record(format_args!($($arg)*));
    }};
}

/// Scoped capture for assertions over the real session's diagnostic calls.
pub mod captured_logs {
    std::thread_local! {
        static LINES: std::cell::RefCell<Option<Vec<String>>> = const {
            std::cell::RefCell::new(None)
        };
    }

    pub struct Capture;

    pub fn capture() -> Capture {
        LINES.with(|lines| {
            let mut lines = lines.borrow_mut();
            assert!(lines.is_none(), "nested desktop log capture");
            *lines = Some(Vec::new());
        });
        Capture
    }

    impl Capture {
        pub fn take(&self) -> Vec<String> {
            LINES.with(|lines| {
                std::mem::take(lines.borrow_mut().as_mut().expect("active desktop log capture"))
            })
        }
    }

    impl Drop for Capture {
        fn drop(&mut self) {
            LINES.with(|lines| *lines.borrow_mut() = None);
        }
    }

    pub fn record(args: core::fmt::Arguments<'_>) {
        assert!(
            !super::mm::pmm::is_lock_held(),
            "kprintln! must not run while pmm.frames lock is held"
        );
        LINES.with(|lines| {
            if let Some(lines) = lines.borrow_mut().as_mut() {
                lines.push(format!("{args}"));
            }
        });
    }
}

pub mod arch {
    pub fn serial_read_byte() -> Option<u8> {
        super::shell_reader::poll(false)
    }
    pub fn serial_write_byte(byte: u8) {
        super::shell_reader::record(|model| model.echo.push(byte));
    }
    pub fn serial_write(text: &str) {
        super::shell_reader::record(|model| model.echo.extend_from_slice(text.as_bytes()));
    }

    pub mod x86_64 {
        pub mod apic {
            use std::cell::Cell;

            thread_local! {
                static TSC: Cell<u64> = const { Cell::new(0) };
                static TSC_HZ: Cell<u64> = const { Cell::new(0) };
            }

            pub struct ClockGuard;

            impl Drop for ClockGuard {
                fn drop(&mut self) {
                    TSC.with(|c| c.set(0));
                    TSC_HZ.with(|c| c.set(0));
                }
            }

            pub fn arm_clock_for_test(hz: u64, now: u64) -> ClockGuard {
                TSC_HZ.with(|c| c.set(hz));
                TSC.with(|c| c.set(now));
                ClockGuard
            }

            pub fn advance_tsc_for_test(ticks: u64) {
                TSC.with(|c| c.set(c.get().wrapping_add(ticks)));
            }

            pub fn rdtsc() -> u64 {
                TSC.with(Cell::get)
            }

            pub fn tsc_hz() -> u64 {
                TSC_HZ.with(Cell::get)
            }
        }
    }
}

pub mod graphics {
    use std::cell::Cell;

    /// Host stand-in for the GOP pixel format. `fb::begin` calls `name`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum PixelFormat {
        Rgb,
        Bgr,
    }

    impl PixelFormat {
        pub const fn name(self) -> &'static str {
            match self {
                PixelFormat::Rgb => "RGB32",
                PixelFormat::Bgr => "BGR32",
            }
        }
    }

    /// Host stand-in for the GOP descriptor. Width and height follow the
    /// screen-size stand-in. The default format is Bgr and stride equals width.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Descriptor {
        pub width: usize,
        pub height: usize,
        pub stride: usize,
        pub format: PixelFormat,
    }

    #[derive(Clone, Copy)]
    enum Script {
        Default,
        Absent,
        Fixed(Descriptor),
    }

    thread_local! {
        static SIZE: Cell<(usize, usize)> = const { Cell::new((1280, 800)) };
        static SCRIPT: Cell<Script> = const { Cell::new(Script::Default) };
    }

    pub struct ScreenGuard;

    impl Drop for ScreenGuard {
        fn drop(&mut self) {
            SIZE.with(|s| s.set((1280, 800)));
        }
    }

    /// Restores the scripted descriptor. The screen size stays as set.
    pub struct DescriptorGuard;

    impl Drop for DescriptorGuard {
        fn drop(&mut self) {
            SCRIPT.with(|script| script.set(Script::Default));
        }
    }

    pub fn set_screen_for_test(width: usize, height: usize) -> ScreenGuard {
        SIZE.with(|s| s.set((width, height)));
        ScreenGuard
    }

    /// Next `descriptor()` calls return `None` until this guard drops.
    pub fn refuse_descriptor_for_test() -> DescriptorGuard {
        SCRIPT.with(|script| script.set(Script::Absent));
        DescriptorGuard
    }

    /// Next `descriptor()` calls return `desc` until this guard drops.
    pub fn fix_descriptor_for_test(desc: Descriptor) -> DescriptorGuard {
        SCRIPT.with(|script| script.set(Script::Fixed(desc)));
        DescriptorGuard
    }

    pub fn descriptor() -> Option<Descriptor> {
        SCRIPT.with(|script| match script.get() {
            Script::Default => {
                let (width, height) = SIZE.with(Cell::get);
                Some(Descriptor {
                    width,
                    height,
                    stride: width,
                    format: PixelFormat::Bgr,
                })
            }
            Script::Absent => None,
            Script::Fixed(desc) => Some(desc),
        })
    }
}

pub mod mm {
    pub mod heap {
        use std::cell::Cell;

        type Snapshot = (usize, usize, usize); // size, used, peak used
        std::thread_local! {
            static SNAPSHOT: Cell<Snapshot> = const { Cell::new((usize::MAX, 0, 0)) };
        }

        /// Keep the restore guard on this thread, including during unwinding.
        pub(crate) fn with_snapshot_for_test<T>(snapshot: Snapshot, run: impl FnOnce() -> T) -> T {
            struct Restore(Snapshot);
            impl Drop for Restore {
                fn drop(&mut self) {
                    SNAPSHOT.with(|value| value.set(self.0));
                }
            }

            let _restore = Restore(SNAPSHOT.with(|value| value.replace(snapshot)));
            run()
        }

        pub fn size_bytes() -> usize {
            SNAPSHOT.with(Cell::get).0
        }

        pub fn used_bytes() -> usize {
            SNAPSHOT.with(Cell::get).1
        }

        pub fn peak_used_bytes() -> usize {
            SNAPSHOT.with(Cell::get).2
        }
    }

    /// Host stand-in for `kernel/src/mm/pmm.rs` used by included `pmm_pixels.rs`
    /// tests: backs page runs with pinned heap slices, enforces an optional page
    /// budget, allows scripted `fa.free` refusals, and tracks lock-hold state so
    /// `captured_logs::record` verifies lock-ordering rule 3 (no `kprintln!`
    /// while `pmm.frames` is held).
    pub mod pmm {
        use std::cell::{Cell, RefCell};

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub struct PhysFrame {
            pub start: u64,
        }

        struct Run {
            addr: u64,
            pages: u64,
            _storage: Box<[u32]>,
        }

        #[derive(Default)]
        pub struct FrameAlloc {
            page_budget: Option<u64>,
            live_pages: u64,
            live: Vec<Run>,
            leaked: Vec<Run>,
            refuse_free_addrs: Vec<u64>,
            refuse_all_frees: bool,
            alloc_requests: Vec<u64>,
            free_calls: Vec<(u64, u64, bool)>,
        }

        impl FrameAlloc {
            pub fn free(&mut self, addr: u64, pages: u64) -> bool {
                if pages == 0 {
                    self.free_calls.push((addr, pages, true));
                    return true;
                }
                let Some(pos) = self
                    .live
                    .iter()
                    .position(|run| run.addr == addr && run.pages == pages)
                else {
                    self.free_calls.push((addr, pages, false));
                    return false;
                };
                if self.refuse_all_frees || self.refuse_free_addrs.contains(&addr) {
                    let run = self.live.remove(pos);
                    self.leaked.push(run);
                    self.free_calls.push((addr, pages, false));
                    return false;
                }
                self.live.remove(pos);
                self.live_pages = self.live_pages.saturating_sub(pages);
                self.free_calls.push((addr, pages, true));
                true
            }
        }

        std::thread_local! {
            static STATE: RefCell<FrameAlloc> = RefCell::new(FrameAlloc::default());
            static LOCK_HELD: Cell<bool> = const { Cell::new(false) };
        }

        struct LockGuard;
        impl Drop for LockGuard {
            fn drop(&mut self) {
                LOCK_HELD.with(|held| held.set(false));
            }
        }

        pub struct ResetGuard;
        impl Drop for ResetGuard {
            fn drop(&mut self) {
                STATE.with(|s| *s.borrow_mut() = FrameAlloc::default());
                LOCK_HELD.with(|held| held.set(false));
            }
        }

        pub fn reset(page_budget: Option<u64>) -> ResetGuard {
            STATE.with(|s| {
                *s.borrow_mut() = FrameAlloc {
                    page_budget,
                    ..FrameAlloc::default()
                };
            });
            LOCK_HELD.with(|held| held.set(false));
            ResetGuard
        }

        pub fn refuse_free_for(addr: u64) {
            STATE.with(|s| s.borrow_mut().refuse_free_addrs.push(addr));
        }

        pub fn set_refuse_all_frees(refuse: bool) {
            STATE.with(|s| s.borrow_mut().refuse_all_frees = refuse);
        }

        pub fn alloc_requests() -> Vec<u64> {
            STATE.with(|s| s.borrow().alloc_requests.clone())
        }

        pub fn free_calls() -> Vec<(u64, u64, bool)> {
            STATE.with(|s| s.borrow().free_calls.clone())
        }

        pub fn live_pages() -> u64 {
            STATE.with(|s| s.borrow().live_pages)
        }

        pub fn live_runs() -> Vec<(u64, u64)> {
            STATE.with(|s| s.borrow().live.iter().map(|r| (r.addr, r.pages)).collect())
        }

        pub fn is_lock_held() -> bool {
            LOCK_HELD.with(Cell::get)
        }

        pub fn with<R>(f: impl FnOnce(&mut FrameAlloc) -> R) -> R {
            LOCK_HELD.with(|held| {
                assert!(!held.replace(true), "recursive pmm::with acquisition");
            });
            let _guard = LockGuard;
            STATE.with(|s| f(&mut s.borrow_mut()))
        }

        pub fn alloc_frame_range(pages: u64) -> Option<PhysFrame> {
            with(|fa| {
                fa.alloc_requests.push(pages);
                if pages == 0 {
                    return None;
                }
                if let Some(budget) = fa.page_budget {
                    match fa.live_pages.checked_add(pages) {
                        Some(next) if next <= budget => {}
                        _ => return None,
                    }
                }
                let words = usize::try_from(pages).ok()?.checked_mul(1024)?;
                let mut storage = vec![0u32; words].into_boxed_slice();
                let addr = storage.as_mut_ptr() as u64;
                fa.live_pages += pages;
                fa.live.push(Run {
                    addr,
                    pages,
                    _storage: storage,
                });
                Some(PhysFrame { start: addr })
            })
        }
    }
}

pub mod proc {
    pub fn sched_step() -> bool {
        false
    }
}

pub mod input {
    pub fn poll_shell_byte() -> Option<u8> {
        super::shell_reader::poll(true)
    }
    pub fn fb_service() {
        super::shell_reader::edit(super::shell_reader::Edit::Service);
    }
    pub fn telemetry_accepted(_: bool) {
        super::shell_reader::record(|model| model.accepted += 1);
    }
    pub fn telemetry_rejected() {
        super::shell_reader::record(|model| model.rejected += 1);
    }
    pub fn fb_newline() {
        super::shell_reader::edit(super::shell_reader::Edit::Newline);
    }
    pub fn fb_backspace() {
        super::shell_reader::edit(super::shell_reader::Edit::Backspace);
    }
    pub fn fb_insert(byte: u8) {
        super::shell_reader::edit(super::shell_reader::Edit::Insert(byte));
    }

    pub mod mirror {
        use std::cell::RefCell;
        use std::collections::VecDeque;

        #[derive(Default)]
        struct Queue {
            bytes: VecDeque<u8>,
            truncated: bool,
        }

        thread_local! {
            static QUEUE: RefCell<Queue> = RefCell::new(Queue::default());
        }

        pub struct Reset;

        impl Drop for Reset {
            fn drop(&mut self) {
                QUEUE.with(|q| *q.borrow_mut() = Queue::default());
            }
        }

        pub fn arm_for_test() -> Reset {
            QUEUE.with(|q| *q.borrow_mut() = Queue::default());
            Reset
        }

        pub fn push_bytes_for_test(bytes: &[u8]) {
            QUEUE.with(|q| {
                let mut q = q.borrow_mut();
                for &byte in bytes {
                    if byte != b'\r' {
                        q.bytes.push_back(byte);
                    }
                }
            });
        }

        pub fn set_truncated_for_test() {
            QUEUE.with(|q| q.borrow_mut().truncated = true);
        }

        pub fn pop() -> Option<u8> {
            QUEUE.with(|q| q.borrow_mut().bytes.pop_front())
        }

        pub fn take_truncated() -> bool {
            QUEUE.with(|q| std::mem::replace(&mut q.borrow_mut().truncated, false))
        }
    }
}

/// Thread-local scripted endpoints for the included production shell reader.
/// No script means inert input/output, as in the other host stand-ins.
pub(crate) mod shell_reader {
    use std::{cell::RefCell, collections::VecDeque};

    #[derive(Clone, Copy)]
    pub enum Edit { Service, Newline, Backspace, Insert(u8) }

    #[derive(Default)]
    pub struct Model {
        pub keyboard: bool,
        pub bytes: VecDeque<Option<u8>>,
        pub consumed: usize,
        pub services: Vec<usize>,
        pub echo: Vec<u8>,
        pub edits: Vec<&'static str>,
        pub accepted: usize,
        pub rejected: usize,
        pub on_edit: Option<fn(Edit)>,
    }

    thread_local! {
        static MODEL: RefCell<Option<Model>> = const { RefCell::new(None) };
    }

    pub struct Script;
    pub fn install(model: Model) -> Script {
        MODEL.with(|slot| {
            let mut slot = slot.borrow_mut();
            assert!(slot.is_none(), "one shell script per thread");
            *slot = Some(model);
        });
        Script
    }
    impl Drop for Script {
        fn drop(&mut self) {
            MODEL.with(|slot| *slot.borrow_mut() = None);
        }
    }

    pub fn update<T>(f: impl FnOnce(&mut Model) -> T) -> T {
        MODEL.with(|slot| f(slot.borrow_mut().as_mut().expect("active shell script")))
    }
    pub(super) fn record(f: impl FnOnce(&mut Model)) {
        MODEL.with(|slot| {
            if let Some(model) = slot.borrow_mut().as_mut() { f(model); }
        });
    }
    pub(super) fn poll(keyboard: bool) -> Option<u8> {
        MODEL.with(|slot| {
            let mut slot = slot.borrow_mut();
            let model = slot.as_mut()?;
            if model.keyboard != keyboard { return None; }
            let byte = model.bytes.pop_front().expect("script exhausted");
            if byte.is_some() { model.consumed += 1; }
            byte
        })
    }
    pub(super) fn edit(event: Edit) {
        let mut callback = None;
        record(|model| {
            match event {
                Edit::Service => model.services.push(model.consumed),
                Edit::Newline => model.edits.push("newline"),
                Edit::Backspace => model.edits.push("backspace"),
                Edit::Insert(_) => model.edits.push("insert"),
            }
            callback = model.on_edit;
        });
        // The script borrow ends before any real session/compositor call.
        if let Some(callback) = callback { callback(event); }
    }
}
