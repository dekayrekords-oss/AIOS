//! DESKTOP-3 — the terminal window's content: the shell's text grid in a
//! window.
//!
//! `input::fb` renders a [`TextTerminal`] and a [`LineEdit`] across the whole
//! screen. This module owns the same pair for a *window*: line editing and
//! mirrored shell output go in, pixels for the window's client area come out.
//! It is the adapter that lets the existing shell run inside a frame instead
//! of owning the display.
//!
//! Pure by construction: no device, no `crate::` item, no allocation and no
//! global, so it is host-tested through `#[path]` in `xtask` exactly like
//! [`super::look`]. The session owns one [`TermWin`], feeds it the same bytes
//! the framebuffer console gets, and hands [`TermWin::render`] the window's
//! client surface.
//!
//! The grid is drawn at 8 or 16 pixels per cell and never in between: the
//! font is 8x8 with one bit per pixel, so those two sizes are crisp and a
//! 7-pixel cell would drop glyph columns. A client area too small for an
//! 8-pixel grid renders as background only rather than at a scale nobody
//! chose.
//!
//! The grid size is a const parameter, because the window and the screen have
//! to agree about it: 80x24 at 8 pixels is the console's own grid and fits
//! anywhere, while 60x20 at 16 pixels is the same window with text twice the
//! size on a 1024-wide screen. The session picks one from the screen it gets;
//! [`DEFAULT_COLS`] x [`DEFAULT_ROWS`] is the fallback.

use aios_ps2kbd::{Damage, LineEdit};
use aios_text_render::{draw_cell, Surface, TextTerminal};

use super::look::Look;

/// Columns in the grid the framebuffer console uses, and the window's default.
pub const DEFAULT_COLS: usize = 80;
/// Rows in the grid the framebuffer console uses, and the window's default.
pub const DEFAULT_ROWS: usize = 24;
/// Padding between the client edge and the grid, in pixels.
pub const PAD: usize = 4;
/// The small cell size: one pixel per font pixel.
pub const CELL_SMALL: usize = 8;
/// The large cell size: two pixels per font pixel.
pub const CELL_LARGE: usize = 16;

/// Palette index the shell's own output is drawn in (bright white).
const OUTPUT_FG: u8 = 15;
/// Palette index typed input is drawn in (light grey).
const INPUT_FG: u8 = 7;
/// Palette index the prompt is drawn in (bright green).
const PROMPT_FG: u8 = 10;
/// Palette index the banner is drawn in (bright yellow).
const BANNER_FG: u8 = 11;
/// Palette index every cell's background uses (black).
const BG: u8 = 0;

/// The shell's terminal as a window's content, over a `COLS` x `ROWS` grid.
pub struct TermWin<const COLS: usize = DEFAULT_COLS, const ROWS: usize = DEFAULT_ROWS> {
    term: TextTerminal<COLS, ROWS>,
    edit: LineEdit<COLS, ROWS>,
}

impl<const COLS: usize, const ROWS: usize> Default for TermWin<COLS, ROWS> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const COLS: usize, const ROWS: usize> TermWin<COLS, ROWS> {
    /// An empty terminal: a blank grid, no prompt, no input.
    pub const fn new() -> Self {
        Self {
            term: TextTerminal::new(),
            edit: LineEdit::new(),
        }
    }

    /// Clear the grid and write the banner. Returns the damage.
    pub fn reset(&mut self) -> Damage {
        self.term.reset();
        self.edit.clear();
        let mut dmg = Damage::none();
        self.term.set_colors(BANNER_FG, BG);
        for byte in b"AIOS desktop terminal\n" {
            dmg = dmg.union(self.edit.write_output(&mut self.term, *byte));
        }
        self.term.set_colors(INPUT_FG, BG);
        dmg
    }

    /// Start a fresh input line with the prompt. Returns the damage.
    pub fn prompt(&mut self) -> Damage {
        self.edit.clear();
        let mut dmg = Damage::none();
        self.term.set_colors(PROMPT_FG, BG);
        for byte in b"aios> " {
            dmg = dmg.union(self.edit.write_output(&mut self.term, *byte));
        }
        self.term.set_colors(INPUT_FG, BG);
        dmg
    }

    /// Feed one typed byte. Printable ASCII and tab are drawn; anything else
    /// is left for the shell to interpret and reports no damage.
    pub fn insert(&mut self, byte: u8) -> Damage {
        self.term.set_colors(INPUT_FG, BG);
        match byte {
            0x20..=0x7E => self.edit.insert_char(&mut self.term, byte as char),
            b'\t' => self.edit.insert_tab(&mut self.term),
            _ => Damage::none(),
        }
    }

    /// Erase the last typed character. Returns the damage.
    pub fn backspace(&mut self) -> Damage {
        self.term.set_colors(INPUT_FG, BG);
        self.edit.backspace(&mut self.term)
    }

    /// End the input line. Returns the damage.
    pub fn newline(&mut self) -> Damage {
        self.term.set_colors(INPUT_FG, BG);
        self.edit.break_line(&mut self.term)
    }

    /// Feed one byte of shell output. Returns the damage.
    pub fn write_output(&mut self, byte: u8) -> Damage {
        self.term.set_colors(OUTPUT_FG, BG);
        self.edit.write_output(&mut self.term, byte)
    }

    /// Feed a run of shell output, unioning the damage. A `truncated` tail
    /// appends the marker the framebuffer console uses, so a reader can tell
    /// that output was dropped rather than silently missing.
    pub fn write_output_run(&mut self, bytes: &[u8], truncated: bool) -> Damage {
        let mut dmg = Damage::none();
        for &byte in bytes {
            dmg = dmg.union(self.write_output(byte));
        }
        if truncated {
            for &byte in b"\n[terminal: output truncated]\n" {
                dmg = dmg.union(self.write_output(byte));
            }
        }
        dmg
    }

    /// The grid's cells, row-major.
    #[cfg(test)]
    pub fn cells(&self) -> &[[aios_text_render::Cell; COLS]; ROWS] {
        self.term.cells()
    }

    /// The cursor's `(column, row)`.
    pub fn cursor(&self) -> (usize, usize) {
        self.term.cursor()
    }

    /// The cell size a `w x h` client area gets: 16 pixels when a 2:1 grid
    /// fits, 8 pixels when a 1:1 grid fits, `None` when neither does.
    pub fn cell_px(w: usize, h: usize) -> Option<usize> {
        let fit_w = w.saturating_sub(2 * PAD) / COLS;
        let fit_h = h.saturating_sub(2 * PAD) / ROWS;
        let fit = fit_w.min(fit_h);
        if fit >= CELL_LARGE {
            Some(CELL_LARGE)
        } else if fit >= CELL_SMALL {
            Some(CELL_SMALL)
        } else {
            None
        }
    }

    /// The client size that fits the grid exactly at `cell` pixels per cell.
    pub const fn client_px(cell: usize) -> (usize, usize) {
        (2 * PAD + COLS * cell, 2 * PAD + ROWS * cell)
    }

    /// Draw the rows `y0..=y1` of the grid into `surface`, background first.
    ///
    /// This is what an edit repaints: the rows its damage covers, not the whole
    /// grid. Out-of-range rows are clipped, and the cursor underline is drawn
    /// when its row is in range — an underline under the cell the cursor sits
    /// on, because a block would hide the character just typed.
    pub fn render_rows(&self, surface: &mut Surface<'_>, look: &Look, y0: usize, y1: usize) {
        let (w, h) = (surface.width(), surface.height());
        let format = surface.format();
        let Some(cell) = Self::cell_px(w, h) else {
            return;
        };
        let last = ROWS.saturating_sub(1);
        let (y0, y1) = (y0.min(last), y1.min(last));
        if y0 > y1 {
            return;
        }
        let top = PAD + y0 * cell;
        let bottom = PAD + (y1 + 1) * cell;
        surface.fill_rect(0, top, w, bottom - top, look.term_bg.to_pixel(format));
        let cells = self.term.cells();
        for (y, row) in cells.iter().enumerate().take(y1 + 1).skip(y0) {
            for (x, c) in row.iter().enumerate() {
                draw_cell(surface, PAD + x * cell, PAD + y * cell, cell, cell, c);
            }
        }
        let (cx, cy) = self.term.cursor();
        if cx < COLS && cy >= y0 && cy <= y1 {
            surface.fill_rect(
                PAD + cx * cell,
                PAD + cy * cell + cell - 2,
                cell,
                2,
                look.prompt_fg.to_pixel(format),
            );
        }
    }

    /// Repaint what an edit changed into the window's client surface, and
    /// return the client-space rectangle to mark damaged.
    ///
    /// `dmg` is the damage the edit reported; `last_cursor` is where the cursor
    /// was before it, because the cursor moves with almost every edit and its
    /// old cell has to be repainted too. `None` when there is nothing to
    /// repaint or the client cannot hold a grid — the caller then damages the
    /// whole window.
    ///
    /// Rasterizing here is what makes an edit visible at all: the compositor
    /// repaints a window from its client buffer, so a damage rectangle without
    /// new pixels in that buffer shows the frame from before the edit.
    pub fn repaint_damage(
        &self,
        surface: &mut Surface<'_>,
        look: &Look,
        dmg: Damage,
        last_cursor: (usize, usize),
    ) -> Option<(usize, usize, usize, usize)> {
        if dmg.is_empty() {
            return None;
        }
        let (w, h) = (surface.width(), surface.height());
        let cell = Self::cell_px(w, h)?;
        let (cx, cy) = self.term.cursor();
        let mut dmg = dmg;
        if last_cursor.0 < COLS && last_cursor.1 < ROWS {
            dmg = dmg.union(Damage::cell(last_cursor.0, last_cursor.1));
        }
        if cx < COLS && cy < ROWS {
            dmg = dmg.union(Damage::cell(cx, cy));
        }
        let (y0, y1) = if dmg.full {
            (0, ROWS.saturating_sub(1))
        } else {
            (dmg.y0 as usize, dmg.y1 as usize)
        };
        self.render_rows(surface, look, y0, y1);
        let (x, y, dw, dh) = dmg.pixel_rect(COLS, ROWS, cell, cell)?;
        Some((x + PAD, y + PAD, dw, dh))
    }

    /// Draw the whole grid into `surface`, which is the window's client area.
    ///
    /// Returns the number of cells drawn; `0` when the client is too small for
    /// an 8-pixel grid, in which case only the background is painted.
    pub fn render(&self, surface: &mut Surface<'_>, look: &Look) -> usize {
        let (w, h) = (surface.width(), surface.height());
        surface.fill_rect(0, 0, w, h, look.term_bg.to_pixel(surface.format()));
        if Self::cell_px(w, h).is_none() {
            return 0;
        }
        self.render_rows(surface, look, 0, ROWS.saturating_sub(1));
        COLS * ROWS
    }
}
