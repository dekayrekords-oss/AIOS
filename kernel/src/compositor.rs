//! Phase 14: smart compositor UI.
//!
//! Extends the Phase 8 terminal emulator with ML-driven layout decisions.
//! In a full implementation, a neural model would predict optimal window
//! positions based on user intent. Here we provide a deterministic layout
//! engine that arranges terminal windows in a tiling pattern.

#![allow(dead_code)]

use alloc::string::String;
use alloc::vec::Vec;

/// A terminal window managed by the compositor.
pub struct Window {
    pub id: u64,
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
    pub title: String,
    pub active: bool,
}

/// Tiling window manager — arranges windows in a grid.
pub struct WindowManager {
    windows: Vec<Window>,
    cols: usize,
    rows: usize,
}

impl WindowManager {
    pub const fn new() -> Self {
        Self {
            windows: Vec::new(),
            cols: 4,
            rows: 3,
        }
    }

    pub fn add_window(&mut self, title: &str) -> u64 {
        let id = self.windows.len() as u64 + 1;
        let cols = self.cols;
        let rows = self.rows;
        let col = (id as usize - 1) % cols;
        let row = (id as usize - 1) / cols;
        let cell_w = crate::desktop::terminal::TERM_COLS / cols;
        let cell_h = crate::desktop::terminal::TERM_ROWS / rows;
        self.windows.push(Window {
            id,
            x: col * cell_w,
            y: row * cell_h,
            width: cell_w,
            height: cell_h,
            title: String::from(title),
            active: false,
        });
        if let Some(w) = self.windows.last_mut() {
            w.active = true;
        }
        id
    }

    pub fn layout(&mut self) {
        let cols = self.cols;
        let rows = self.rows;
        for (i, win) in self.windows.iter_mut().enumerate() {
            let col = i % cols;
            let row = i / cols;
            let cell_w = crate::desktop::terminal::TERM_COLS / cols;
            let cell_h = crate::desktop::terminal::TERM_ROWS / rows;
            win.x = col * cell_w;
            win.y = row * cell_h;
            win.width = cell_w;
            win.height = cell_h;
        }
    }

    pub fn count(&self) -> usize {
        self.windows.len()
    }

    pub fn dump(&self) {
        crate::kprintln!(
            "compositor (Phase 14): {} window(s), {}x{} grid",
            self.count(),
            self.cols,
            self.rows
        );
        for w in &self.windows {
            crate::kprintln!(
                "  [{}] '{}' {}x{}@({},{}) {}",
                w.id,
                w.title,
                w.width,
                w.height,
                w.x,
                w.y,
                if w.active { "(active)" } else { "" }
            );
        }
    }
}

use core::cell::UnsafeCell;

struct WmWrapper(UnsafeCell<WindowManager>);
unsafe impl Sync for WmWrapper {}

static WM: WmWrapper = WmWrapper(UnsafeCell::new(WindowManager::new()));

fn wm() -> &'static mut WindowManager {
    unsafe { &mut *WM.0.get() }
}

/// Initialize the smart compositor window manager.
pub fn init() {
    let w = wm();
    w.add_window("shell");
    w.layout();
    crate::kprintln!("Phase 14: smart compositor UI initialized (layout engine: tiling)");
}

/// Dump the current window layout.
pub fn dump() {
    wm().dump();
}

/// Layout request from ML model (stub — accepts intent string, returns layout).
pub fn layout_intent(intent: &str) -> u64 {
    let w = wm();
    w.add_window(intent);
    w.layout();
    let count = w.count() as u64;
    crate::kprintln!(
        "compositor: layout intent '{}' -> {} windows",
        intent,
        count
    );
    count
}
