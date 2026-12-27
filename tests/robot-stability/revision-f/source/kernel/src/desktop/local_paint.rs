//! Fixed-pixel paint for the local Assistant chat panel.

use super::{glyph_or_fallback, Cell, Surface, GLYPH_H, GLYPH_W};

const X0: usize = 16;
const Y0: usize = 12;
const CELL_W: usize = 13;
const CELL_H: usize = 21;

fn color(surface: &Surface<'_>, rgb: (u8, u8, u8)) -> u32 {
    surface.format().pack(rgb.0, rgb.1, rgb.2)
}

/// Paint the complete local panel background before its first frame.
pub(super) fn background(surface: &mut Surface<'_>) {
    let bg = color(surface, (16, 24, 35));
    let width = surface.width();
    let height = surface.height();
    surface.fill_rect(0, 0, width, height, bg);
}

fn ink(surface: &Surface<'_>, cell: &Cell) -> u32 {
    let index = if cell.bold && cell.fg < 8 {
        cell.fg | 8
    } else {
        cell.fg
    };
    let rgb = match index & 0x0f {
        9 => (255, 145, 135),  // errors
        10 => (120, 235, 165), // assistant
        11 => (255, 215, 125), // status/caret
        14 => (120, 220, 255), // question
        15 => (238, 244, 255), // body
        8 => (80, 108, 134),
        _ => (190, 205, 220),
    };
    color(surface, rgb)
}

fn cell_bg(surface: &Surface<'_>, cell: &Cell, base: u32) -> u32 {
    match cell.bg & 0x0f {
        3 => color(surface, (48, 91, 118)),  // active text cursor
        7 => color(surface, (92, 108, 120)), // scroll thumb
        8 => color(surface, (43, 57, 70)),   // scroll track
        _ => base,
    }
}

/// Paint exactly one grid row. The caller supplies precisely that row.
pub(super) fn row(surface: &mut Surface<'_>, row: usize, _rows: usize, cells: &[Cell]) {
    let y = Y0 + row * CELL_H;
    let input = row + 1 == _rows;
    let status = row + 2 == _rows;
    let role = cells.first().map(|c| c.fg);
    let question = role == Some(14) && cells.first().is_some_and(|c| c.ch == 'y');
    let reply = role == Some(10) && cells.first().is_some_and(|c| c.ch == 'a');
    let base = color(
        surface,
        if input {
            (31, 50, 72)
        } else if question {
            (23, 44, 61)
        } else if status {
            (20, 33, 48)
        } else {
            (16, 24, 35)
        },
    );
    let width = surface.width();
    surface.fill_rect(0, y, width, CELL_H, base);
    if question || reply || input {
        let accent = color(
            surface,
            if reply {
                (83, 210, 153)
            } else if input {
                (109, 170, 241)
            } else {
                (93, 202, 244)
            },
        );
        surface.fill_rect(5, y + 3, 3, CELL_H - 6, accent);
    }
    for (col, cell) in cells.iter().enumerate() {
        let x = X0 + col * CELL_W;
        if cell.bg != 0 {
            let bg = cell_bg(surface, cell, base);
            if matches!(cell.bg, 7 | 8) {
                surface.fill_rect(x + 5, y, 4, CELL_H, bg);
            } else {
                surface.fill_rect(x, y, CELL_W, CELL_H, bg);
            }
            if cell.bg == 3 {
                let caret = color(surface, (255, 215, 125));
                surface.fill_rect(x.saturating_sub(2), y + 2, 2, CELL_H - 3, caret);
            }
        }
        if cell.ch == ' ' {
            continue;
        }
        let glyph = glyph_or_fallback(cell.ch);
        let fg = ink(surface, cell);
        for gy in 0..GLYPH_H {
            for gx in 0..GLYPH_W {
                if glyph[gy] & (1 << gx) != 0 {
                    surface.fill_rect(x + gx * 2, y + 3 + gy * 2, 2, 2, fg);
                }
            }
        }
    }
}
