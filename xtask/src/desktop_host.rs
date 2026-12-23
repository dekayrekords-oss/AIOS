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
            pub fn rdtsc() -> u64 {
                0
            }

            pub fn tsc_hz() -> u64 {
                0
            }
        }
    }
}

pub mod graphics {
    pub struct Descriptor {
        pub width: usize,
        pub height: usize,
    }

    pub fn descriptor() -> Option<Descriptor> {
        Some(Descriptor {
            width: 1280,
            height: 800,
        })
    }
}

pub mod mm {
    pub mod heap {
        pub fn size_bytes() -> usize {
            usize::MAX
        }

        pub fn used_bytes() -> usize {
            0
        }

        pub fn peak_used_bytes() -> usize {
            0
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
        pub fn pop() -> Option<u8> {
            None
        }

        pub fn take_truncated() -> bool {
            false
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
