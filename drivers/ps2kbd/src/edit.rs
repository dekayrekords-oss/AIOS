//! Editing marks for one console line, and the cells a change actually touches.
//!
//! The shell owns the bytes it will run. This type owns only the matching
//! cells, so Backspace can erase the glyph that was written — including the
//! glyph on the previous row after a wrap — without asking the terminal to
//! step backwards. A Backspace with no mark does not write. Tab stores the
//! cursor to restore and does not blank the columns it skipped, because tab
//! does not ink those columns.
//!
//! [`Damage`] is what the framebuffer glue redraws. A scroll touches every
//! cell. A newline that does not scroll touches none. One typed character
//! touches one cell.

use aios_text_render::{TextTerminal, TAB_WIDTH};

/// How many input bytes one line records. Matches the boot shell's `LINE_MAX`.
pub const MARK_CAP: usize = 128;

const TOMB: u8 = 0xFF;
const KIND_GLYPH: u8 = 1;
const KIND_CURSOR: u8 = 2;

/// What a console update changed.
///
/// `cells` counts glyphs that changed. `full` means the grid scrolled (or the
/// caller asked for the whole grid), and the rectangle is then the whole grid.
/// An empty value means the cursor moved, or nothing did, and no pixel changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Damage {
    pub full: bool,
    pub cells: u32,
    pub x0: u16,
    pub y0: u16,
    pub x1: u16,
    pub y1: u16,
}

impl Damage {
    pub const fn none() -> Self {
        Self {
            full: false,
            cells: 0,
            x0: 0,
            y0: 0,
            x1: 0,
            y1: 0,
        }
    }

    pub const fn cell(x: usize, y: usize) -> Self {
        let x = x as u16;
        let y = y as u16;
        Self {
            full: false,
            cells: 1,
            x0: x,
            y0: y,
            x1: x,
            y1: y,
        }
    }

    pub const fn full(cols: usize, rows: usize) -> Self {
        Self {
            full: true,
            cells: (cols as u32).saturating_mul(rows as u32),
            x0: 0,
            y0: 0,
            x1: cols.saturating_sub(1) as u16,
            y1: rows.saturating_sub(1) as u16,
        }
    }

    pub const fn is_empty(self) -> bool {
        !self.full && self.cells == 0
    }

    /// Pixel rectangle for one presentation blit: `(x, y, w, h)` in the
    /// offscreen console buffer.
    ///
    /// `cell_w` and `cell_h` are the viewport's scaled glyph size (`8` at
    /// scale 1, `16` at scale 2). A full update is the whole grid. An empty
    /// update returns `None`, so the caller does not blit. The origin is the
    /// console buffer, not the GOP scanout. The viewport offset is added when
    /// the rectangle is copied to the display.
    pub fn pixel_rect(
        self,
        cols: usize,
        rows: usize,
        cell_w: usize,
        cell_h: usize,
    ) -> Option<(usize, usize, usize, usize)> {
        if self.is_empty() || cell_w == 0 || cell_h == 0 || cols == 0 || rows == 0 {
            return None;
        }
        if self.full {
            let w = cols.checked_mul(cell_w)?;
            let h = rows.checked_mul(cell_h)?;
            return Some((0, 0, w, h));
        }
        let x0 = self.x0 as usize;
        let y0 = self.y0 as usize;
        let x1 = self.x1 as usize;
        let y1 = self.y1 as usize;
        if x0 > x1 || y0 > y1 || x1 >= cols || y1 >= rows {
            return None;
        }
        let w = (x1 - x0 + 1).checked_mul(cell_w)?;
        let h = (y1 - y0 + 1).checked_mul(cell_h)?;
        Some((x0.checked_mul(cell_w)?, y0.checked_mul(cell_h)?, w, h))
    }

    pub fn union(self, other: Self) -> Self {
        if other.is_empty() {
            return self;
        }
        if self.is_empty() {
            return other;
        }
        if self.full || other.full {
            return Self {
                full: true,
                cells: self.cells.max(other.cells),
                x0: self.x0.min(other.x0),
                y0: self.y0.min(other.y0),
                x1: self.x1.max(other.x1),
                y1: self.y1.max(other.y1),
            };
        }
        Self {
            full: false,
            cells: self.cells.saturating_add(other.cells),
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }
}

#[derive(Clone, Copy)]
struct Mark {
    x: u8,
    y: u8,
    kind: u8,
}

impl Mark {
    const fn glyph(x: usize, y: usize) -> Self {
        Self {
            x: x as u8,
            y: y as u8,
            kind: KIND_GLYPH,
        }
    }

    const fn cursor(x: usize, y: usize) -> Self {
        Self {
            x: x as u8,
            y: y as u8,
            kind: KIND_CURSOR,
        }
    }

    const fn tomb() -> Self {
        Self {
            x: TOMB,
            y: TOMB,
            kind: KIND_CURSOR,
        }
    }

    const fn is_tomb(self) -> bool {
        self.x == TOMB || self.y == TOMB
    }
}

/// Marks for the line currently being typed.
///
/// `COLS` and `ROWS` match the terminal. Both must be below 255 so a
/// tombstone can use `0xFF`. The cursor value `x == COLS` is stored: that is
/// the terminal's deferred wrap, one column past the last inked cell.
pub struct LineEdit<const COLS: usize, const ROWS: usize> {
    marks: [Mark; MARK_CAP],
    len: usize,
}

impl<const COLS: usize, const ROWS: usize> Default for LineEdit<COLS, ROWS> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const COLS: usize, const ROWS: usize> LineEdit<COLS, ROWS> {
    pub const fn new() -> Self {
        assert!(COLS > 0 && ROWS > 0 && COLS < 255 && ROWS < 255);
        Self {
            marks: [Mark::tomb(); MARK_CAP],
            len: 0,
        }
    }

    pub fn clear(&mut self) {
        self.len = 0;
    }

    pub fn tracked(&self) -> usize {
        self.len
    }

    /// Ink one printable character and remember the cell it landed in.
    pub fn insert_char(&mut self, term: &mut TextTerminal<COLS, ROWS>, ch: char) -> Damage {
        let code = ch as u32;
        if !(0x20..0x7F).contains(&code) {
            return Damage::none();
        }
        self.commit_glyph(term, ch, true)
    }

    /// Advance to the next tab stop. The mark restores the cursor. Skipped
    /// cells are left as they were.
    pub fn insert_tab(&mut self, term: &mut TextTerminal<COLS, ROWS>) -> Damage {
        // The shell stores at most MARK_CAP bytes. A further tab would move
        // the cursor without a stored byte, so the cells would no longer match
        // the line the shell will run.
        if self.len >= MARK_CAP {
            return Damage::none();
        }
        let (x, y) = term.cursor();
        let next = (x / TAB_WIDTH + 1) * TAB_WIDTH;
        let scrolled = next >= COLS && y + 1 >= ROWS;
        if scrolled {
            self.scroll_marks();
        }
        let mark = if scrolled {
            if y == 0 {
                Mark::tomb()
            } else {
                Mark::cursor(x, y - 1)
            }
        } else {
            Mark::cursor(x, y)
        };
        term.put_char('\t');
        self.push_mark(mark);
        if scrolled {
            Damage::full(COLS, ROWS)
        } else {
            Damage::none()
        }
    }

    /// Undo one tracked input byte.
    ///
    /// No mark: leave the grid alone. That is the column-zero case where the
    /// cursor is on the origin and the line has nothing to erase. A glyph mark
    /// blanks that cell and parks the cursor on it. A tab mark only moves the
    /// cursor back. A mark whose row has scrolled off the top is spent.
    pub fn backspace(&mut self, term: &mut TextTerminal<COLS, ROWS>) -> Damage {
        if self.len == 0 {
            return Damage::none();
        }
        self.len -= 1;
        let mark = self.marks[self.len];
        if mark.is_tomb() {
            return Damage::none();
        }
        let x = mark.x as usize;
        let y = mark.y as usize;
        if mark.kind == KIND_CURSOR {
            self.place_cursor(term, x, y);
            return Damage::none();
        }
        if x >= COLS || y >= ROWS {
            return Damage::none();
        }
        term.set_cursor(x, y);
        term.put_char(' ');
        term.put_char('\u{8}');
        Damage::cell(x, y)
    }

    /// End the input line. Marks are dropped. The previous line stays on screen.
    pub fn break_line(&mut self, term: &mut TextTerminal<COLS, ROWS>) -> Damage {
        self.commit_newline(term, true)
    }

    /// Draw one byte of command output.
    ///
    /// Output is not an edit mark, so a later Backspace does not eat it.
    /// `\r` is ignored. Any other non-text byte is drawn as `?`. A scroll
    /// moves existing input marks up with the grid.
    pub fn write_output(&mut self, term: &mut TextTerminal<COLS, ROWS>, byte: u8) -> Damage {
        match byte {
            b'\n' => self.commit_newline(term, false),
            b'\r' => Damage::none(),
            0x20..=0x7E => self.commit_glyph(term, byte as char, false),
            _ => self.commit_glyph(term, '?', false),
        }
    }

    fn commit_glyph(
        &mut self,
        term: &mut TextTerminal<COLS, ROWS>,
        ch: char,
        track: bool,
    ) -> Damage {
        if track && self.len >= MARK_CAP {
            return Damage::none();
        }
        let (x, y) = term.cursor();
        let scrolled = x >= COLS && y + 1 >= ROWS;
        if scrolled {
            self.scroll_marks();
        }
        term.put_char(ch);
        let (cx, cy) = term.cursor();
        if cx == 0 {
            return if scrolled {
                Damage::full(COLS, ROWS)
            } else {
                Damage::none()
            };
        }
        let gx = cx - 1;
        let gy = cy;
        if track {
            self.push_mark(Mark::glyph(gx, gy));
        }
        if scrolled {
            Damage::full(COLS, ROWS)
        } else {
            Damage::cell(gx, gy)
        }
    }

    fn commit_newline(&mut self, term: &mut TextTerminal<COLS, ROWS>, clear_marks: bool) -> Damage {
        let y = term.cursor().1;
        let scrolled = y + 1 >= ROWS;
        if scrolled && !clear_marks {
            self.scroll_marks();
        }
        if clear_marks {
            self.len = 0;
        }
        term.put_char('\n');
        if scrolled {
            Damage::full(COLS, ROWS)
        } else {
            Damage::none()
        }
    }

    fn scroll_marks(&mut self) {
        for mark in &mut self.marks[..self.len] {
            if mark.y == 0 || mark.y == TOMB {
                *mark = Mark::tomb();
            } else {
                mark.y -= 1;
            }
        }
    }

    fn push_mark(&mut self, mark: Mark) {
        if self.len >= MARK_CAP {
            return;
        }
        self.marks[self.len] = mark;
        self.len += 1;
    }

    /// Park at `(x, y)`. `x == COLS` is the deferred wrap, which `set_cursor`
    /// cannot represent: it clamps to the last column. Rewriting that last
    /// cell with its own glyph advances the cursor back to `COLS`.
    fn place_cursor(&self, term: &mut TextTerminal<COLS, ROWS>, x: usize, y: usize) {
        if y >= ROWS {
            return;
        }
        if x < COLS {
            term.set_cursor(x, y);
            return;
        }
        if x != COLS {
            term.set_cursor(COLS - 1, y);
            return;
        }
        let Some(cell) = term.cell(COLS - 1, y) else {
            return;
        };
        let fg = term.fg();
        let bg = term.bg();
        term.set_colors(cell.fg, cell.bg);
        term.set_bold(cell.bold);
        term.set_cursor(COLS - 1, y);
        term.put_char(cell.ch);
        term.set_colors(fg, bg);
        // The console glue does not use bold. The rewrite above borrowed the
        // cell's own bold bit, and there is no getter to put the previous
        // value back.
        term.set_bold(false);
    }
}
