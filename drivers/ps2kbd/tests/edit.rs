//! Console editing: wrap, column zero, the line limit, and how many cells move.

use std::time::Instant;

use aios_ps2kbd::{Damage, LineEdit, MARK_CAP};
use aios_text_render::{draw_cell, Cell, PixelFormat, Surface, TextTerminal};

const COLS: usize = 80;
const ROWS: usize = 24;

fn row(term: &TextTerminal<COLS, ROWS>, y: usize) -> String {
    term.cells()[y].iter().map(|cell| cell.ch).collect()
}

fn type_chars(
    ed: &mut LineEdit<COLS, ROWS>,
    term: &mut TextTerminal<COLS, ROWS>,
    n: usize,
    ch: char,
) {
    for _ in 0..n {
        ed.insert_char(term, ch);
    }
}

#[test]
fn backspace_at_origin_with_no_mark_does_not_write() {
    let mut term = TextTerminal::<COLS, ROWS>::new();
    term.put_char('Q');
    term.set_cursor(0, 0);
    let mut ed = LineEdit::<COLS, ROWS>::new();
    let dmg = ed.backspace(&mut term);
    assert!(dmg.is_empty());
    assert_eq!(term.cell(0, 0).unwrap().ch, 'Q');
    assert_eq!(term.cursor(), (0, 0));
}

#[test]
fn backspace_unwraps_a_wrapped_line_and_then_the_previous_cell() {
    let mut term = TextTerminal::<COLS, ROWS>::new();
    term.write_str("aios> ");
    let mut ed = LineEdit::<COLS, ROWS>::new();
    type_chars(&mut ed, &mut term, 75, 'x');
    assert_eq!(term.cell(79, 0).unwrap().ch, 'x');
    assert_eq!(term.cell(0, 1).unwrap().ch, 'x');
    assert_eq!(term.cursor(), (1, 1));

    let dmg = ed.backspace(&mut term);
    assert_eq!(dmg, Damage::cell(0, 1));
    assert_eq!(term.cell(0, 1).unwrap().ch, ' ');
    assert_eq!(term.cell(79, 0).unwrap().ch, 'x');
    assert_eq!(term.cursor(), (0, 1));

    let dmg = ed.backspace(&mut term);
    assert_eq!(dmg, Damage::cell(79, 0));
    assert_eq!(term.cell(79, 0).unwrap().ch, ' ');
    assert_eq!(term.cursor(), (79, 0));
    assert!(row(&term, 1).chars().all(|ch| ch == ' '));
}

#[test]
fn one_hundred_then_thirty_backspaces_leave_seventy() {
    let mut term = TextTerminal::<COLS, ROWS>::new();
    let mut ed = LineEdit::<COLS, ROWS>::new();
    type_chars(&mut ed, &mut term, 100, 'x');
    for _ in 0..30 {
        ed.backspace(&mut term);
    }
    assert_eq!(ed.tracked(), 70);
    assert_eq!(term.cursor(), (70, 0));
    assert_eq!(&row(&term, 0)[..70], &"x".repeat(70));
    assert!(row(&term, 0)[70..].chars().all(|ch| ch == ' '));
    assert!(row(&term, 1).chars().all(|ch| ch == ' '));
}

#[test]
fn line_limit_round_trip_returns_to_the_prompt_cursor() {
    let mut term = TextTerminal::<COLS, ROWS>::new();
    term.write_str("aios> ");
    let mut ed = LineEdit::<COLS, ROWS>::new();
    type_chars(&mut ed, &mut term, MARK_CAP, 'x');
    assert_eq!(ed.tracked(), MARK_CAP);
    // 6 prompt columns, then 74 on that row, then 54 on the next. No scroll.
    assert_eq!(term.cell(79, 0).unwrap().ch, 'x');
    assert_eq!(term.cell(53, 1).unwrap().ch, 'x');
    assert_eq!(term.cell(54, 1).unwrap().ch, ' ');
    for _ in 0..MARK_CAP {
        ed.backspace(&mut term);
    }
    assert_eq!(ed.tracked(), 0);
    assert_eq!(term.cursor(), (6, 0));
    for y in 0..3 {
        assert!(row(&term, y).chars().all(|ch| ch != 'x'));
    }
}

#[test]
fn newline_does_not_redraw_and_backspace_does_not_eat_the_previous_line() {
    let mut term = TextTerminal::<COLS, ROWS>::new();
    let mut ed = LineEdit::<COLS, ROWS>::new();
    ed.insert_char(&mut term, 'A');
    let before = term.clone();
    let dmg = ed.break_line(&mut term);
    assert!(dmg.is_empty());
    assert_eq!(term.cells(), before.cells());
    assert_eq!(ed.tracked(), 0);
    assert!(ed.backspace(&mut term).is_empty());
    assert_eq!(term.cell(0, 0).unwrap().ch, 'A');
}

#[test]
fn newline_on_the_last_row_is_a_full_grid() {
    let mut term = TextTerminal::<COLS, ROWS>::new();
    term.set_cursor(3, ROWS - 1);
    term.put_char('Z');
    let mut ed = LineEdit::<COLS, ROWS>::new();
    let dmg = ed.break_line(&mut term);
    assert!(dmg.full);
    assert_eq!(dmg.cells, (COLS * ROWS) as u32);
    assert_eq!(term.cursor(), (0, ROWS - 1));
    assert_eq!(term.cell(3, ROWS - 2).unwrap().ch, 'Z');
    assert_eq!(term.cell(3, ROWS - 1).unwrap().ch, ' ');
}

#[test]
fn one_insert_damages_one_cell() {
    let mut term = TextTerminal::<COLS, ROWS>::new();
    let mut ed = LineEdit::<COLS, ROWS>::new();
    let dmg = ed.insert_char(&mut term, 'q');
    assert_eq!(dmg, Damage::cell(0, 0));
    assert!(!dmg.full);
    assert_eq!(dmg.cells, 1);
}

#[test]
fn tab_restores_the_cursor_without_blanking_skipped_cells() {
    let mut term = TextTerminal::<COLS, ROWS>::new();
    let mut ed = LineEdit::<COLS, ROWS>::new();
    ed.insert_char(&mut term, 'A');
    let dmg = ed.insert_tab(&mut term);
    assert!(dmg.is_empty());
    assert_eq!(term.cursor(), (8, 0));
    assert_eq!(term.cell(0, 0).unwrap().ch, 'A');
    assert_eq!(term.cell(1, 0).unwrap().ch, ' ');
    assert!(ed.backspace(&mut term).is_empty());
    assert_eq!(term.cursor(), (1, 0));
    assert_eq!(term.cell(0, 0).unwrap().ch, 'A');
}

#[test]
fn tab_after_a_full_row_restores_the_deferred_cursor() {
    let mut term = TextTerminal::<COLS, ROWS>::new();
    let mut ed = LineEdit::<COLS, ROWS>::new();
    type_chars(&mut ed, &mut term, COLS, 'x');
    assert_eq!(term.cursor(), (COLS, 0));
    let kept = term.cell(COLS - 1, 0).unwrap().ch;
    ed.insert_tab(&mut term);
    assert_eq!(term.cursor(), (0, 1));
    assert!(ed.backspace(&mut term).is_empty());
    assert_eq!(term.cursor(), (COLS, 0));
    assert_eq!(term.cell(COLS - 1, 0).unwrap().ch, kept);
}

#[test]
fn wrap_on_the_last_row_scrolls_marks_before_the_new_glyph() {
    let mut term = TextTerminal::<COLS, ROWS>::new();
    term.set_cursor(COLS - 1, ROWS - 1);
    let mut ed = LineEdit::<COLS, ROWS>::new();
    let first = ed.insert_char(&mut term, 'a');
    assert_eq!(first, Damage::cell(COLS - 1, ROWS - 1));
    let second = ed.insert_char(&mut term, 'b');
    assert!(second.full);
    assert_eq!(term.cell(0, ROWS - 1).unwrap().ch, 'b');
    assert_eq!(term.cell(COLS - 1, ROWS - 2).unwrap().ch, 'a');

    assert_eq!(ed.backspace(&mut term), Damage::cell(0, ROWS - 1));
    assert_eq!(term.cell(0, ROWS - 1).unwrap().ch, ' ');
    assert_eq!(ed.backspace(&mut term), Damage::cell(COLS - 1, ROWS - 2));
    assert_eq!(term.cell(COLS - 1, ROWS - 2).unwrap().ch, ' ');
    assert_eq!(term.cursor(), (COLS - 1, ROWS - 2));
}

#[test]
fn prompt_is_six_cells_and_output_is_not_an_edit_mark() {
    let mut term = TextTerminal::<COLS, ROWS>::new();
    let mut ed = LineEdit::<COLS, ROWS>::new();
    let mut dmg = Damage::none();
    for byte in b"aios> " {
        dmg = dmg.union(ed.write_output(&mut term, *byte));
    }
    assert_eq!(dmg.cells, 6);
    assert!(!dmg.full);
    assert_eq!(ed.tracked(), 0);

    ed.insert_char(&mut term, 'a');
    let out = ed.write_output(&mut term, b'Z');
    assert_eq!(out.cells, 1);
    assert_eq!(ed.tracked(), 1);
    ed.backspace(&mut term);
    assert_eq!(term.cell(6, 0).unwrap().ch, ' ');
    assert_eq!(term.cell(7, 0).unwrap().ch, 'Z');
}

#[test]
fn output_newlines_are_free_until_the_grid_scrolls() {
    let mut term = TextTerminal::<COLS, ROWS>::new();
    let mut ed = LineEdit::<COLS, ROWS>::new();
    let mut dmg = Damage::none();
    for _ in 0..ROWS - 1 {
        dmg = dmg.union(ed.write_output(&mut term, b'\n'));
    }
    assert!(dmg.is_empty());
    let scrolled = ed.write_output(&mut term, b'\n');
    assert!(scrolled.full);
    assert_eq!(scrolled.cells, (COLS * ROWS) as u32);
}

#[test]
fn tracked_insert_past_the_line_limit_does_not_draw() {
    let mut term = TextTerminal::<COLS, ROWS>::new();
    term.write_str("aios> ");
    let mut ed = LineEdit::<COLS, ROWS>::new();
    type_chars(&mut ed, &mut term, MARK_CAP, 'x');
    let before = term.clone();
    let extra = ed.insert_char(&mut term, 'a');
    assert!(extra.is_empty());
    assert_eq!(ed.tracked(), MARK_CAP);
    assert_eq!(term.cells(), before.cells());
    let tab = ed.insert_tab(&mut term);
    assert!(tab.is_empty());
    assert_eq!(term.cursor(), before.cursor());
    let mut xs = 0usize;
    for y in 0..ROWS {
        for x in 0..COLS {
            if term.cell(x, y).unwrap().ch == 'x' {
                xs += 1;
            }
        }
    }
    // 74 on the prompt row (columns 6..79) and 54 on the next row.
    assert_eq!(xs, MARK_CAP);
}

#[test]
fn one_cell_and_full_grid_pixel_rects_follow_the_scale() {
    let one = Damage::cell(6, 0);
    assert_eq!(one.pixel_rect(COLS, ROWS, 8, 8), Some((48, 0, 8, 8)));
    assert_eq!(one.pixel_rect(COLS, ROWS, 16, 16), Some((96, 0, 16, 16)));
    let full = Damage::full(COLS, ROWS);
    assert_eq!(full.pixel_rect(COLS, ROWS, 8, 8), Some((0, 0, 640, 192)));
    assert_eq!(full.pixel_rect(COLS, ROWS, 16, 16), Some((0, 0, 1280, 384)));
    assert_eq!(Damage::none().pixel_rect(COLS, ROWS, 8, 8), None);
    // Bytes on the wire: one scaled cell, one full-width row, the console.
    assert_eq!(16 * 16 * 4, 1024);
    assert_eq!(1280 * 16 * 4, 81_920);
    assert_eq!(1280 * 384 * 4, 1_966_080);
    assert_eq!(640 * 8 * 4, 20_480);
}

#[test]
fn full_grid_render_touches_more_than_one_cell() {
    let mut buf = vec![0u32; COLS * 8 * ROWS * 8];
    let mut surface =
        Surface::new(&mut buf, COLS * 8, ROWS * 8, COLS * 8, PixelFormat::GOP_BGR).unwrap();
    let mut term = TextTerminal::<COLS, ROWS>::new();
    let mut ed = LineEdit::<COLS, ROWS>::new();
    ed.insert_char(&mut term, 'q');

    let paints = 20u32;
    let started = Instant::now();
    for _ in 0..paints {
        term.render_into(&mut surface).unwrap();
    }
    let full = started.elapsed();
    let cell = term.cell(0, 0).unwrap();
    let started = Instant::now();
    for _ in 0..paints {
        draw_cell(&mut surface, 0, 0, 8, 8, &cell);
    }
    let one = started.elapsed();
    let ratio = full.as_nanos() / one.as_nanos().max(1);
    eprintln!(
        "present: render_into {COLS}x{ROWS} x{paints} = {full:?}; draw_cell x{paints} = {one:?}; ratio {ratio}"
    );
    assert!(full > one);
    assert_eq!(Cell::blank(0).ch, ' ');
    assert_eq!((COLS * ROWS) as u32, 1920);
}
