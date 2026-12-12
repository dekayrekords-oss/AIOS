//! A cell-grid terminal that renders itself into a [`Surface`].
//!
//! The terminal is an **owned value**, not a global: `TextTerminal<80, 25>` is
//! a plain struct a test can put on the stack, and every behaviour below is a
//! method on it. Nothing in this module reads or writes ambient state, so two
//! terminals cannot interfere and a test needs no setup or teardown.
//!
//! ## Model
//!
//! * a grid of [`COLS`] x [`ROWS`] [`Cell`]s, each holding a `char` and its
//!   colours — so an unsupported character is *stored* faithfully and only the
//!   renderer decides what to draw for it;
//! * a cursor `(x, y)`. After writing the last column the cursor is allowed to
//!   sit at `x == COLS`; the wrap happens when the **next** character is
//!   written. This is deferred wrap: it keeps a full-width line from turning
//!   into a blank line when the following byte is `\n`, and it is asserted by
//!   [`tests::wrapping_is_deferred_to_the_next_character`];
//! * scrolling shifts the grid up one row and blanks the last row with the
//!   terminal's current background.
//!
//! ## What is deliberately not here
//!
//! Escape-sequence parsing, screen acquisition and any mapping of a physical
//! framebuffer are *not* part of this crate. This is the deterministic
//! offscreen layer: characters in, pixels out, given a surface someone else
//! owns.

use crate::font::{glyph_or_fallback, GLYPH_H, GLYPH_W};
use crate::palette::{palette_for, DEFAULT_BG, DEFAULT_FG};
use crate::surface::Surface;

/// Columns a tab advances to.
pub const TAB_WIDTH: usize = 8;

/// One character cell.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Cell {
    /// The character stored here, verbatim. `' '` when blank.
    pub ch: char,
    /// Foreground palette index, 0..=15.
    pub fg: u8,
    /// Background palette index, 0..=15.
    pub bg: u8,
    /// When set, a foreground index below 8 is brightened at draw time.
    pub bold: bool,
}

impl Cell {
    /// A blank cell with `fg = DEFAULT_FG`, `bg = bg`, not bold.
    pub const fn blank(bg: u8) -> Self {
        Self {
            ch: ' ',
            fg: DEFAULT_FG,
            bg,
            bold: false,
        }
    }
}

impl Default for Cell {
    fn default() -> Self {
        Self::blank(DEFAULT_BG)
    }
}

/// Why a terminal could not be drawn into a surface.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RenderError {
    /// The surface cannot give every cell at least one pixel: either the grid
    /// is empty or `surface.width() / COLS` (or the height equivalent) is 0.
    /// Refused rather than drawing a subset of the grid at an arbitrary scale.
    CellTooSmall { cell_w: usize, cell_h: usize },
}

/// A `COLS` x `ROWS` character grid that renders into a pixel surface.
#[derive(Clone, Debug)]
pub struct TextTerminal<const COLS: usize, const ROWS: usize> {
    cells: [[Cell; COLS]; ROWS],
    cursor_x: usize,
    cursor_y: usize,
    fg: u8,
    bg: u8,
    bold: bool,
}

impl<const COLS: usize, const ROWS: usize> Default for TextTerminal<COLS, ROWS> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const COLS: usize, const ROWS: usize> TextTerminal<COLS, ROWS> {
    /// A blank terminal with the default colours and the cursor at the origin.
    pub const fn new() -> Self {
        Self {
            cells: [[Cell::blank(DEFAULT_BG); COLS]; ROWS],
            cursor_x: 0,
            cursor_y: 0,
            fg: DEFAULT_FG,
            bg: DEFAULT_BG,
            bold: false,
        }
    }

    /// Grid width in cells.
    pub const fn cols(&self) -> usize {
        COLS
    }

    /// Grid height in cells.
    pub const fn rows(&self) -> usize {
        ROWS
    }

    /// The whole grid, row-major.
    pub fn cells(&self) -> &[[Cell; COLS]; ROWS] {
        &self.cells
    }

    /// A copy of one cell, or `None` when the coordinate is outside the grid.
    pub fn cell(&self, x: usize, y: usize) -> Option<Cell> {
        if x >= COLS || y >= ROWS {
            return None;
        }
        Some(self.cells[y][x])
    }

    /// The cursor position. `x` may equal `COLS` after a full row (see the
    /// module note on deferred wrap).
    pub fn cursor(&self) -> (usize, usize) {
        (self.cursor_x, self.cursor_y)
    }

    /// Move the cursor, clamping to the grid. A zero-sized grid is a no-op.
    pub fn set_cursor(&mut self, x: usize, y: usize) {
        if COLS == 0 || ROWS == 0 {
            return;
        }
        self.cursor_x = x.min(COLS - 1);
        self.cursor_y = y.min(ROWS - 1);
    }

    /// Set the foreground and background palette indices.
    pub fn set_colors(&mut self, fg: u8, bg: u8) {
        self.fg = fg;
        self.bg = bg;
    }

    /// The current foreground index.
    pub fn fg(&self) -> u8 {
        self.fg
    }

    /// The current background index.
    pub fn bg(&self) -> u8 {
        self.bg
    }

    /// Set the bold attribute.
    pub fn set_bold(&mut self, bold: bool) {
        self.bold = bold;
    }

    /// Blank every cell with the **current** background, and home the cursor.
    ///
    /// Colours and bold are left alone — clearing the screen is not a reason
    /// to forget what colour the caller asked for. Use [`reset`](Self::reset)
    /// for a full return to defaults.
    pub fn clear(&mut self) {
        let blank = [Cell::blank(self.bg); COLS];
        for row in self.cells.iter_mut() {
            *row = blank;
        }
        self.cursor_x = 0;
        self.cursor_y = 0;
    }

    /// [`clear`](Self::clear) and then restore the default colours.
    pub fn reset(&mut self) {
        self.fg = DEFAULT_FG;
        self.bg = DEFAULT_BG;
        self.bold = false;
        self.clear();
    }

    /// Write one character, applying the control characters this layer owns.
    ///
    /// `\n` breaks the line, `\r` returns to column 0, `\t` advances to the
    /// next [`TAB_WIDTH`] stop (wrapping if that is past the last column), and
    /// backspace steps back one column without erasing. Every other character
    /// — including ones the font cannot draw — is stored in a cell.
    pub fn put_char(&mut self, c: char) {
        if COLS == 0 || ROWS == 0 {
            return;
        }
        match c {
            '\n' => self.newline(),
            '\r' => self.cursor_x = 0,
            '\t' => {
                let next = (self.cursor_x / TAB_WIDTH + 1) * TAB_WIDTH;
                if next >= COLS {
                    self.newline();
                } else {
                    self.cursor_x = next;
                }
            }
            '\u{8}' => self.cursor_x = self.cursor_x.saturating_sub(1),
            _ => self.write_cell(c),
        }
    }

    /// Write every character of `s`, as [`put_char`](Self::put_char) does.
    pub fn write_str(&mut self, s: &str) {
        for c in s.chars() {
            self.put_char(c);
        }
    }

    fn write_cell(&mut self, c: char) {
        if self.cursor_x >= COLS {
            self.newline();
        }
        if self.cursor_y >= ROWS {
            self.scroll_up();
        }
        self.cells[self.cursor_y][self.cursor_x] = Cell {
            ch: c,
            fg: self.fg,
            bg: self.bg,
            bold: self.bold,
        };
        self.cursor_x += 1;
    }

    fn newline(&mut self) {
        if COLS == 0 || ROWS == 0 {
            return;
        }
        self.cursor_x = 0;
        self.cursor_y += 1;
        if self.cursor_y >= ROWS {
            self.scroll_up();
        }
    }

    fn scroll_up(&mut self) {
        if COLS == 0 || ROWS == 0 {
            return;
        }
        for y in 1..ROWS {
            self.cells[y - 1] = self.cells[y];
        }
        self.cells[ROWS - 1] = [Cell::blank(self.bg); COLS];
        self.cursor_y = ROWS - 1;
    }

    /// Draw the grid into `surface`.
    ///
    /// Each cell gets a `cell_w x cell_h` rectangle where
    /// `cell_w = surface.width() / COLS` and `cell_h = surface.height() / ROWS`
    /// (integer division). Only that rectangle is written: any remainder
    /// columns and rows — and any stride padding — are left exactly as the
    /// caller had them, so a caller can compose this with other drawing.
    ///
    /// Returns [`RenderError::CellTooSmall`] rather than drawing at a scale it
    /// did not choose when a cell would be less than one pixel.
    pub fn render_into(&self, surface: &mut Surface<'_>) -> Result<(), RenderError> {
        let (cell_w, cell_h) = crate::framebuffer::cell_size(surface, COLS, ROWS)?;
        for y in 0..ROWS {
            for x in 0..COLS {
                let px = x * cell_w;
                let py = y * cell_h;
                draw_cell(surface, px, py, cell_w, cell_h, &self.cells[y][x]);
            }
        }
        Ok(())
    }
}

/// Draw one cell at `(px, py)` scaled to `cell_w x cell_h`.
///
/// The background is painted first over the whole cell, then each set bit of
/// the glyph is expanded to the rectangle that bit covers. Expansion is
/// nearest-neighbour by integer division, so an 8x8 glyph in an 8x8 cell is
/// exactly one pixel per bit, and a 16x16 cell is exactly 2x2 per bit — both
/// are asserted in the integration tests.
///
/// **Colours are packed in the surface's own [`PixelFormat`], not a fixed
/// one.** An earlier revision called `palette()`, which is hardcoded to
/// `Bgra8888`, so a surface declared as `Bgrx8888` or `Rgbx8888` was still
/// filled with `Bgra8888` words — the declared format was carried and then
/// ignored by the only code that writes pixels. On a real framebuffer that is
/// a channel swap; it is asserted against in `tests/render.rs`.
pub fn draw_cell(
    surface: &mut Surface<'_>,
    px: usize,
    py: usize,
    cell_w: usize,
    cell_h: usize,
    cell: &Cell,
) {
    if cell_w == 0 || cell_h == 0 {
        return;
    }
    let format = surface.format();
    let fg_index = if cell.bold && cell.fg < 8 {
        cell.fg | 8
    } else {
        cell.fg
    };
    surface.fill_rect(px, py, cell_w, cell_h, palette_for(format, cell.bg));

    let glyph = glyph_or_fallback(cell.ch);
    for (gy, row) in glyph.iter().enumerate() {
        if *row == 0 {
            continue;
        }
        for gx in 0..GLYPH_W {
            if row & (1 << gx) == 0 {
                continue;
            }
            let x0 = px + gx * cell_w / GLYPH_W;
            let x1 = px + (gx + 1) * cell_w / GLYPH_W;
            let y0 = py + gy * cell_h / GLYPH_H;
            let y1 = py + (gy + 1) * cell_h / GLYPH_H;
            surface.fill_rect(x0, y0, x1 - x0, y1 - y0, palette_for(format, fg_index));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::surface::PixelFormat;

    fn surface_buf<const COLS: usize, const ROWS: usize>() -> Vec<u32> {
        vec![0u32; COLS * 8 * ROWS * 8]
    }

    #[test]
    fn a_new_terminal_is_blank_and_homed() {
        let t: TextTerminal<10, 3> = TextTerminal::new();
        assert_eq!(t.cols(), 10);
        assert_eq!(t.rows(), 3);
        assert_eq!(t.cursor(), (0, 0));
        assert_eq!(t.fg(), DEFAULT_FG);
        assert_eq!(t.bg(), DEFAULT_BG);
        for y in 0..3 {
            for x in 0..10 {
                assert_eq!(t.cell(x, y), Some(Cell::blank(DEFAULT_BG)));
            }
        }
        assert_eq!(t.cell(10, 0), None);
        assert_eq!(t.cell(0, 3), None);
    }

    #[test]
    fn characters_are_stored_verbatim_with_their_attributes() {
        let mut t: TextTerminal<10, 3> = TextTerminal::new();
        t.set_colors(1, 4);
        t.set_bold(true);
        t.write_str("hi");
        assert_eq!(
            t.cell(0, 0),
            Some(Cell {
                ch: 'h',
                fg: 1,
                bg: 4,
                bold: true
            })
        );
        assert_eq!(t.cell(1, 0).unwrap().ch, 'i');
        assert_eq!(t.cursor(), (2, 0));
    }

    #[test]
    fn control_characters_do_what_they_say() {
        let mut t: TextTerminal<10, 3> = TextTerminal::new();
        t.write_str("ab\rX");
        assert_eq!(t.cell(0, 0).unwrap().ch, 'X');
        assert_eq!(t.cell(1, 0).unwrap().ch, 'b', "'\\r' does not erase");

        let mut t: TextTerminal<10, 3> = TextTerminal::new();
        t.write_str("ab\u{8}Z");
        assert_eq!(t.cursor(), (2, 0));
        assert_eq!(t.cell(1, 0).unwrap().ch, 'Z', "backspace overwrites");

        let mut t: TextTerminal<10, 3> = TextTerminal::new();
        t.put_char('\t');
        assert_eq!(t.cursor(), (8, 0), "tab advances to the next 8-stop");
    }

    #[test]
    fn wrapping_is_deferred_to_the_next_character() {
        let mut t: TextTerminal<4, 3> = TextTerminal::new();
        t.write_str("abcd");
        assert_eq!(t.cursor(), (4, 0), "cursor may rest past the last column");
        assert_eq!(t.cell(3, 0).unwrap().ch, 'd');
        t.put_char('e');
        assert_eq!(t.cell(0, 1).unwrap().ch, 'e', "the next char wraps");
        assert_eq!(t.cursor(), (1, 1));
    }

    #[test]
    fn scrolling_keeps_the_newest_rows_and_blanks_the_last() {
        let mut t: TextTerminal<4, 2> = TextTerminal::new();
        t.write_str("aa\nbb\ncc");
        assert_eq!(t.cell(0, 0).unwrap().ch, 'b', "row 0 moved up");
        assert_eq!(t.cell(0, 1).unwrap().ch, 'c');
        assert_eq!(t.cursor(), (2, 1));

        let mut t: TextTerminal<4, 1> = TextTerminal::new();
        t.set_colors(7, 5);
        t.write_str("x\ny");
        assert_eq!(t.cell(0, 0).unwrap().ch, 'y');
        assert_eq!(
            t.cell(1, 0),
            Some(Cell::blank(5)),
            "the new last row uses the current background"
        );
    }

    #[test]
    fn clear_keeps_colours_and_reset_restores_them() {
        let mut t: TextTerminal<4, 2> = TextTerminal::new();
        t.set_colors(3, 6);
        t.write_str("zz");
        t.clear();
        assert_eq!(t.cursor(), (0, 0));
        assert_eq!(t.cell(0, 0), Some(Cell::blank(6)));
        assert_eq!(t.fg(), 3, "clear is not a colour reset");
        t.reset();
        assert_eq!(t.fg(), DEFAULT_FG);
        assert_eq!(t.bg(), DEFAULT_BG);
        assert_eq!(t.cell(0, 0), Some(Cell::blank(DEFAULT_BG)));
    }

    #[test]
    fn set_cursor_clamps_to_the_grid() {
        let mut t: TextTerminal<4, 2> = TextTerminal::new();
        t.set_cursor(99, 99);
        assert_eq!(t.cursor(), (3, 1));
        t.set_cursor(0, 0);
        assert_eq!(t.cursor(), (0, 0));
    }

    #[test]
    fn a_terminal_too_large_for_the_surface_is_refused() {
        let mut buf = surface_buf::<4, 2>();
        let mut s = Surface::new(&mut buf, 4 * 8, 2 * 8, 4 * 8, PixelFormat::Bgra8888).unwrap();
        let t: TextTerminal<40, 2> = TextTerminal::new();
        assert_eq!(
            t.render_into(&mut s),
            Err(RenderError::CellTooSmall {
                cell_w: 0,
                cell_h: 8
            })
        );
    }
}
