//! Deterministic offscreen text rendering for the AIOS console.
//!
//! This crate is the text-rendering prerequisite for a graphical console: it
//! turns stored characters into pixels in a caller-owned buffer, with no
//! device access, no allocation and no global state. The three pieces are:
//!
//! * [`Surface`] — an explicit, validated view of a `&mut [u32]`. It is the
//!   only way to get pixels out, and it refuses a geometry that would write
//!   past the buffer.
//! * [`font`] — an original 8x8 bitmap font for U+0020..=U+007E, stored as
//!   reviewable ASCII art, with a defined fallback for anything else.
//! * [`TextTerminal`] — an owned cell grid (characters, colours, cursor,
//!   wrapping, scrolling, clearing) that renders itself into a `Surface`.
//!
//! ## What this crate is not
//!
//! It does not acquire a screen, map a framebuffer, parse escape sequences, or
//! know anything about the architecture. Those live with the platform code
//! that calls it: the kernel's desktop terminal keeps its VT-100 byte parser
//! and its global, and delegates the *drawing* to [`draw_cell`] here. Keeping
//! the split this way is what makes every rule in this crate testable on the
//! host.
//!
//! ## The surface contract, in one place
//!
//! `Surface::new(buf, width, height, stride, format)` succeeds only when
//! `width > 0`, `height > 0`, `stride >= width`, `stride * height` does not
//! overflow `usize`, and `buf.len() >= stride * height`. Every write is then
//! clipped to the `width x height` window and stride padding is never touched.
//! `docs/WORKBUDDY_TEXT_RENDER_20261005.md` states the same contract as an
//! interface specification.
//!
//! ## Example
//!
//! ```
//! use aios_text_render::{PixelFormat, Surface, TextTerminal};
//!
//! // An 8x8-cell terminal needs a 16x8 pixel surface for two columns.
//! let mut buf = [0u32; 2 * 8 * 8];
//! let mut surface = Surface::new(&mut buf, 16, 8, 16, PixelFormat::Bgra8888).unwrap();
//! let mut term: TextTerminal<2, 1> = TextTerminal::new();
//! term.write_str("A");
//! term.render_into(&mut surface).unwrap();
//!
//! // 'A' has an apex pixel at glyph column 2, row 0 -- pixel (2, 0) on screen.
//! let ink = aios_text_render::palette(7);
//! assert_eq!(surface.pixel(2, 0), Some(ink));
//! // ...and its crossbar spans the whole glyph at row 4.
//! assert_eq!(surface.pixel(0, 4), Some(ink));
//! ```

#![cfg_attr(not(test), no_std)]

pub mod font;
pub mod framebuffer;
pub mod palette;
pub mod surface;
pub mod terminal;
pub mod vt;

pub use font::{
    glyph, glyph_or_fallback, FALLBACK_GLYPH, FIRST_CHAR, FONT8X8, GLYPH_H, GLYPH_W, LAST_CHAR,
};
pub use framebuffer::{
    blit, cell_size, draw_grid, draw_grid_with, render_grid, AdapterError, Source, Target,
};
pub use palette::{palette, palette_for, DEFAULT_BG, DEFAULT_FG, PALETTE_RGB};
pub use surface::{required_len, PixelFormat, Surface, SurfaceError};
pub use terminal::{draw_cell, Cell, RenderError, TextTerminal, TAB_WIDTH};
