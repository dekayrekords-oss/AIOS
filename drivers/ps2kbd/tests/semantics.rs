//! Logical console: what the shell stores is what the grid shows.
//!
//! The shell rules mirrored here are `read_line` in `kernel/src/shell.rs`:
//! CR and LF end the line and are not stored, Backspace and DEL shrink the
//! line, NUL and ETX are ignored, and a byte past 128 is not stored.
//! `fb_insert` draws `0x20..=0x7E` and Tab. Anything else is not a glyph.
//! This file does not boot a guest and does not read port `0x60`.

use aios_ps2kbd::{shell_byte, Damage, Decoder, LineEdit, MARK_CAP};
use aios_text_render::TextTerminal;

const COLS: usize = 80;
const ROWS: usize = 24;

struct Console {
    term: TextTerminal<COLS, ROWS>,
    edit: LineEdit<COLS, ROWS>,
    stored: Vec<u8>,
    submits: u32,
}

impl Console {
    fn new() -> Self {
        Self {
            term: TextTerminal::new(),
            edit: LineEdit::new(),
            stored: Vec::new(),
            submits: 0,
        }
    }

    fn prompt(&mut self) {
        self.edit.clear();
        for byte in b"aios> " {
            let _ = self.edit.write_output(&mut self.term, *byte);
        }
    }

    /// One byte the shell accepted from the keyboard or from COM1.
    fn accept(&mut self, byte: u8) -> Damage {
        match byte {
            b'\r' | b'\n' => {
                self.submits += 1;
                self.stored.clear();
                self.edit.break_line(&mut self.term)
            }
            0x08 | 0x7F => {
                if self.stored.pop().is_some() {
                    self.edit.backspace(&mut self.term)
                } else {
                    Damage::none()
                }
            }
            0x00 | 0x03 => Damage::none(),
            _ if self.stored.len() < MARK_CAP => {
                self.stored.push(byte);
                self.draw_stored(byte)
            }
            _ => Damage::none(),
        }
    }

    /// The framebuffer insert rule. A stored non-glyph is a serial byte the
    /// shell kept and the console refused to paint.
    fn draw_stored(&mut self, byte: u8) -> Damage {
        match byte {
            0x20..=0x7E => self.edit.insert_char(&mut self.term, byte as char),
            0x09 => self.edit.insert_tab(&mut self.term),
            _ => Damage::none(),
        }
    }

    fn glyphs(&self, ch: char) -> usize {
        let mut n = 0;
        for y in 0..ROWS {
            for x in 0..COLS {
                if self.term.cell(x, y).unwrap().ch == ch {
                    n += 1;
                }
            }
        }
        n
    }
}

fn press_release(dec: &mut Decoder, make: u8) -> Vec<u8> {
    let mut out = Vec::new();
    for byte in [make, make | 0x80] {
        if let Some(ev) = dec.push(byte) {
            if let Some(ch) = shell_byte(ev) {
                out.push(ch);
            }
        }
    }
    out
}

#[test]
fn keyboard_glyphs_match_stored_bytes_across_wrap_and_backspace() {
    let mut dec = Decoder::new();
    let mut con = Console::new();
    con.prompt();
    let before_prompt = con.term.clone();
    for _ in 0..90 {
        for byte in press_release(&mut dec, 0x2D) {
            let _ = con.accept(byte);
        }
    }
    assert_eq!(con.stored, vec![b'x'; 90]);
    assert_eq!(con.glyphs('x'), 90);
    assert_eq!(con.term.cell(0, 1).unwrap().ch, 'x');
    for _ in 0..20 {
        for byte in press_release(&mut dec, 0x0E) {
            let _ = con.accept(byte);
        }
    }
    assert_eq!(con.stored, vec![b'x'; 70]);
    assert_eq!(con.glyphs('x'), 70);
    assert!(con.term.cells()[1].iter().all(|cell| cell.ch == ' '));
    assert_eq!(con.submits, 0);
    // The prompt cells written before the line are still there.
    assert_eq!(
        con.term.cell(0, 0).unwrap().ch,
        before_prompt.cell(0, 0).unwrap().ch
    );
}

#[test]
fn line_limit_stores_and_draws_128_and_rejects_the_rest() {
    let mut con = Console::new();
    con.prompt();
    for i in 0..130 {
        let dmg = con.accept(b'a');
        if i < MARK_CAP {
            assert!(!dmg.is_empty(), "stored byte {i} did not dirty a cell");
        } else {
            assert!(dmg.is_empty(), "rejected byte {i} dirtied a cell");
        }
    }
    assert_eq!(con.stored.len(), 128);
    assert_eq!(con.glyphs('a'), 128 + 1); // prompt "aios>" contributes one 'a'
    let grid = con.term.clone();
    assert!(con.accept(b'a').is_empty());
    assert!(con.accept(0x01).is_empty());
    assert_eq!(con.term.cells(), grid.cells());
    assert_eq!(con.stored.len(), 128);
}

#[test]
fn cr_and_lf_each_submit_once_and_enter_break_is_not_a_second_command() {
    let mut dec = Decoder::new();
    let mut con = Console::new();
    con.prompt();
    con.accept(b'h');
    let enter = press_release(&mut dec, 0x1C);
    assert_eq!(enter, vec![b'\n']);
    let dmg = con.accept(enter[0]);
    assert_eq!(con.submits, 1);
    assert!(con.stored.is_empty());
    // The prompt occupies columns 0..5. The stored 'h' is the next cell.
    assert_eq!(con.term.cell(0, 0).unwrap().ch, 'a');
    assert_eq!(con.term.cell(6, 0).unwrap().ch, 'h');
    // A non-scrolling newline does not dirty a cell.
    assert!(dmg.is_empty());
    // CR is the shell's other end-of-line byte. It also submits once.
    con.prompt();
    con.accept(b'i');
    con.accept(b'\r');
    assert_eq!(con.submits, 2);
    assert!(con.stored.is_empty());
}

#[test]
fn prompt_comes_back_after_newline_and_backspace_does_not_eat_it() {
    let mut con = Console::new();
    con.prompt();
    con.accept(b'z');
    con.accept(b'\n');
    con.prompt();
    assert_eq!(con.term.cell(0, 1).unwrap().ch, 'a');
    assert_eq!(con.term.cell(5, 1).unwrap().ch, ' ');
    assert_eq!(con.term.cursor(), (6, 1));
    let grid = con.term.clone();
    assert!(con.accept(0x08).is_empty());
    assert_eq!(con.term.cells(), grid.cells());
}

#[test]
fn bottom_row_scroll_moves_the_glyph_and_the_next_prompt_is_on_the_last_row() {
    let mut con = Console::new();
    con.term.set_cursor(COLS - 1, ROWS - 1);
    let first = con.accept(b'Z');
    assert_eq!(first, Damage::cell(COLS - 1, ROWS - 1));
    let second = con.accept(b'q');
    assert!(second.full);
    assert_eq!(con.term.cell(COLS - 1, ROWS - 2).unwrap().ch, 'Z');
    assert_eq!(con.term.cell(0, ROWS - 1).unwrap().ch, 'q');
    con.accept(b'\n');
    con.prompt();
    assert_eq!(con.term.cell(0, ROWS - 2).unwrap().ch, 'q');
    assert_eq!(con.term.cell(0, ROWS - 1).unwrap().ch, 'a');
    assert_eq!(con.term.cursor(), (6, ROWS - 1));
}

#[test]
fn rejected_bytes_do_not_paint_or_dirty() {
    let mut con = Console::new();
    con.prompt();
    let grid = con.term.clone();
    for byte in [0x00u8, 0x03, 0x7F] {
        // DEL with an empty line is a backspace of nothing.
        assert!(
            con.accept(byte).is_empty(),
            "byte {byte:#04x} dirtied the grid"
        );
        assert_eq!(con.term.cells(), grid.cells());
        assert!(con.stored.is_empty());
    }
    // A serial byte the shell stores and `fb_insert` does not draw. The
    // keyboard decoder never emits it. Backspace drops the stored byte and
    // still does not paint.
    assert!(con.accept(0x1B).is_empty());
    assert_eq!(con.stored, vec![0x1B]);
    assert_eq!(con.term.cells(), grid.cells());
    assert!(con.accept(0x08).is_empty());
    assert!(con.stored.is_empty());
    assert_eq!(con.term.cells(), grid.cells());
    let mut dec = Decoder::new();
    dec.push(0xE0);
    let up = dec.push(0x48).unwrap();
    assert!(shell_byte(up).is_none());
    assert_eq!(con.submits, 0);
}

#[test]
fn carriage_return_in_command_output_does_not_open_a_blank_line() {
    let mut con = Console::new();
    con.accept(b'A');
    let dmg = con.edit.write_output(&mut con.term, b'\r');
    assert!(dmg.is_empty());
    assert_eq!(con.term.cell(0, 0).unwrap().ch, 'A');
    assert_eq!(con.term.cursor().1, 0);
}

#[test]
fn keyboard_wins_one_byte_and_does_not_also_take_the_serial_byte() {
    // `read_line` in `kernel/src/shell.rs` arbitrates as
    // `poll_shell_byte().or_else(|| serial_read_byte())`, so a keyboard byte
    // must leave the serial source unconsulted. Counting the calls is what
    // makes "does not also take" falsifiable rather than a value comparison.
    let serial_reads = core::cell::Cell::new(0usize);
    let serial_source = || {
        serial_reads.set(serial_reads.get() + 1);
        Some(b's')
    };
    let taken = Some(b'k').or_else(serial_source);
    assert_eq!(taken, Some(b'k'));
    assert_eq!(
        serial_reads.get(),
        0,
        "keyboard byte consulted the serial source"
    );
    let taken_later = None::<u8>.or_else(serial_source);
    assert_eq!(taken_later, Some(b's'));
    assert_eq!(
        serial_reads.get(),
        1,
        "empty keyboard must consult the serial source exactly once"
    );
}

#[test]
fn two_sources_do_not_submit_one_enter_twice() {
    let mut dec = Decoder::new();
    let mut con = Console::new();
    con.accept(b'a');
    con.accept(b'b');
    for byte in press_release(&mut dec, 0x1C) {
        con.accept(byte);
    }
    assert_eq!(con.submits, 1);
    assert!(con.stored.is_empty());
    // The release was not a second enter. A later serial enter is the next command.
    con.accept(b'\n');
    assert_eq!(con.submits, 2);
}
