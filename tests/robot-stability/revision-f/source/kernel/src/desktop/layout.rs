//! DESKTOP-3 — where the session's windows go on a screen of a given size.
//!
//! Pure by construction: no device, no allocation, no `crate::` item beyond
//! the sibling modules it reads metrics from. The session asks [`compute`] for
//! a [`Layout`] and hands the rectangles to the window manager; the host
//! preview asks the same function, so a screenshot taken without a guest shows
//! the arrangement the guest will use.
//!
//! The arrangement is a top bar across the screen, the terminal window under
//! it, and the system-info window under that, all as wide as the terminal. The
//! terminal's grid is 60x20, which is the widest grid that still gets 16-pixel
//! cells on a 1024-wide screen; on a narrower screen the same grid drops to
//! 8-pixel cells rather than shrinking the window off-screen. A screen that
//! fits neither gets no desktop at all, and the caller falls back to the
//! serial console.

use super::look::{BAR_H, GAP};
use super::sysinfo;
use super::termwin::{self, TermWin};
use super::wm::{BORDER, TITLE_BAR_H};

/// Columns in the terminal window's grid.
pub const TERM_COLS: usize = 60;
/// Rows in the terminal window's grid.
pub const TERM_ROWS: usize = 20;

/// The terminal window's type: its grid is fixed, its cell size is not.
pub type TermGrid = TermWin<{ TERM_COLS }, { TERM_ROWS }>;

/// Title of the top bar's panel. A panel draws no title bar, so this is only
/// the name the window manager keeps for it.
pub const BAR_TITLE: &str = "AIOS";
/// Title of the terminal window.
pub const TERM_TITLE: &str = "Terminal";
/// Title of the system-info window.
pub const INFO_TITLE: &str = "System info";

/// Where the three windows go, as outer frames `(x, y, w, h)` in screen
/// pixels, plus the terminal's cell size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    /// The top bar: the whole width, at the top.
    pub bar: (i32, i32, u32, u32),
    /// The terminal window's outer frame.
    pub terminal: (i32, i32, u32, u32),
    /// The system-info window's outer frame.
    pub info: (i32, i32, u32, u32),
    /// The terminal's cell size in pixels: 16 when it fits, else 8.
    pub cell: usize,
}

/// The system-info window's client height: tall enough for its rows and gauge
/// at 2x text, which is what its width allows on every screen the terminal
/// fits.
pub const fn info_client_h() -> usize {
    let needed = sysinfo::gauge_y(2) + sysinfo::GAUGE_H + sysinfo::PAD;
    if needed > sysinfo::WIDE_H {
        needed
    } else {
        sysinfo::WIDE_H
    }
}

/// The explicit local-model workspace keeps all sixty terminal columns while
/// leaving enough space to read answers. Only the terminal uses compact cells.
/// On small screens and in the regular profile retain the original arrangement.
pub fn chat_workspace(screen_w: usize, screen_h: usize) -> Option<Layout> {
    let mut layout = compute(if screen_w >= 1024 { 800 } else { screen_w }, screen_h)?;
    layout.bar.2 = screen_w as u32;
    Some(layout)
}

/// The layout for a `screen_w x screen_h` screen, or `None` when the terminal
/// fits at neither cell size.
pub fn compute(screen_w: usize, screen_h: usize) -> Option<Layout> {
    let border = BORDER as usize;
    let title = TITLE_BAR_H as usize;
    let avail_w = screen_w.checked_sub(2 * GAP)?;
    let info_h = info_client_h() + title + 2 * border;
    // Bar, a gap, the terminal, a gap, the info window, and a gap below it.
    let avail_h = screen_h.checked_sub(BAR_H + 3 * GAP + info_h)?;

    for cell in [termwin::CELL_LARGE, termwin::CELL_SMALL] {
        let (cw, ch) = TermGrid::client_px(cell);
        let w = cw + 2 * border;
        let h = ch + title + 2 * border;
        if w > avail_w || h > avail_h {
            continue;
        }
        let ty = BAR_H + GAP;
        return Some(Layout {
            bar: (0, 0, screen_w as u32, BAR_H as u32),
            terminal: (GAP as i32, ty as i32, w as u32, h as u32),
            info: (GAP as i32, (ty + h + GAP) as i32, w as u32, info_h as u32),
            cell,
        });
    }
    None
}
