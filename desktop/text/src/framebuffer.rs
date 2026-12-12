//! The kernel-facing adapter: a framebuffer *description* plus a cell grid in,
//! pixels out.
//!
//! [`Surface`](crate::Surface) is the low-level contract — a validated view of
//! `&mut [u32]`. This module is the layer a kernel actually calls: it takes the
//! pixel facts a framebuffer descriptor reports (width, height, stride,
//! format), checks them against the grid it is asked to draw, and drives
//! [`draw_cell`](crate::draw_cell) over the cells.
//!
//! ## Why this exists as a separate, tested module
//!
//! The kernel-side scaffold (`kernel/src/desktop/terminal.rs`) used to do this
//! inline, with two defects that only a device would have revealed:
//!
//! * it passed `stride = width` and a hardcoded `PixelFormat::Bgra8888`, so a
//!   descriptor whose stride had alignment padding, or whose format was the
//!   firmware's `Bgr`/`Rgb`, was ignored by the only code that wrote pixels;
//! * the same mistake is easy to make again at the *call site*, because the
//!   descriptor's format and the renderer's format are two different enums that
//!   both say "RGB" and "BGR".
//!
//! Both are cheap to get wrong and expensive to see, so the mapping is written
//! down once, in [`PixelFormat::GOP_BGR`] / [`PixelFormat::GOP_RGB`], and the
//! geometry check is written down once, in [`Target`]. Everything here is
//! `no_std`, allocates nothing, and is host-tested against exact pixels.
//!
//! ## The device boundary is unchanged
//!
//! Nothing in this module touches a device. `dst` is ordinary memory, exactly
//! as [`Surface`](crate::Surface) requires: a `&mut [u32]` over MMIO is already
//! unsound to construct. A backend copies the result into device memory with
//! its own volatile writes — see `docs/WORKBUDDY_TEXT_RENDER_20261005.md` §2.2
//! and §10.

use crate::surface::{PixelFormat, Surface, SurfaceError};
use crate::terminal::{draw_cell, Cell, RenderError};

/// The pixel facts of a framebuffer, as a descriptor reports them.
///
/// This deliberately mirrors `FramebufferDescriptor`'s pixel fields without
/// depending on that type: the crate is `no_std` and must not reach into the
/// kernel, so the kernel constructs a `Target` from its descriptor and the
/// mapping stays visible at the boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    /// Visible width in pixels.
    pub width: usize,
    /// Visible height in pixels.
    pub height: usize,
    /// Pixels per scanline, **including** alignment padding. `>= width`.
    pub stride: usize,
    /// Byte order of a pixel word in memory.
    pub format: PixelFormat,
}

impl Target {
    /// A target from explicit pixel facts.
    pub const fn new(width: usize, height: usize, stride: usize, format: PixelFormat) -> Self {
        Self {
            width,
            height,
            stride,
            format,
        }
    }

    /// A target for a UEFI GOP `PixelFormat::Bgr` framebuffer — OVMF and PC
    /// display hardware, and the format the AIOS backend reports as `Bgr`.
    pub const fn gop_bgr(width: usize, height: usize, stride: usize) -> Self {
        Self::new(width, height, stride, PixelFormat::GOP_BGR)
    }

    /// A target for a UEFI GOP `PixelFormat::Rgb` framebuffer.
    pub const fn gop_rgb(width: usize, height: usize, stride: usize) -> Self {
        Self::new(width, height, stride, PixelFormat::GOP_RGB)
    }

    /// `stride * height`: the number of `u32` words a buffer for this target
    /// must hold, or `None` on overflow. Pairs with
    /// [`required_len`](crate::required_len), which takes the same two numbers.
    pub const fn required_words(&self) -> Option<usize> {
        self.stride.checked_mul(self.height)
    }
}

/// Why an adapter call could not draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdapterError {
    /// The buffer and the target's geometry cannot form a surface. Carries the
    /// [`SurfaceError`] unchanged, so a caller sees `StrideTooSmall` rather
    /// than a generic "invalid geometry".
    Surface(SurfaceError),
    /// The grid cannot be given at least one pixel per cell.
    Render(RenderError),
    /// The cell slice is shorter than `cols * rows`.
    GridTooShort { need: usize, got: usize },
}

impl From<SurfaceError> for AdapterError {
    fn from(e: SurfaceError) -> Self {
        AdapterError::Surface(e)
    }
}

impl From<RenderError> for AdapterError {
    fn from(e: RenderError) -> Self {
        AdapterError::Render(e)
    }
}

/// The `cell_w x cell_h` size a `cols x rows` grid takes in `surface`, or
/// [`RenderError::CellTooSmall`] when either axis would be zero.
///
/// The rule is integer division and it is stated once, here, so the renderer
/// and any caller that wants the drawn region (a damage rectangle, a blit
/// destination) cannot disagree about it. The drawn region is
/// `(cols * cell_w) x (rows * cell_h)` — the remainder columns and rows, and
/// all stride padding, are outside it.
pub fn cell_size(
    surface: &Surface<'_>,
    cols: usize,
    rows: usize,
) -> Result<(usize, usize), RenderError> {
    if cols == 0 || rows == 0 {
        return Err(RenderError::CellTooSmall {
            cell_w: 0,
            cell_h: 0,
        });
    }
    let cell_w = surface.width() / cols;
    let cell_h = surface.height() / rows;
    if cell_w == 0 || cell_h == 0 {
        return Err(RenderError::CellTooSmall { cell_w, cell_h });
    }
    Ok((cell_w, cell_h))
}

/// Draw a `cols x rows` grid of `cells` (row-major, `cols * rows` long) into
/// an already-validated surface.
///
/// Only the `cols * cell_w` by `rows * cell_h` grid area is written; the
/// remainder margin and any stride padding keep whatever the caller had there,
/// so this composes with other drawing on the same surface.
pub fn draw_grid(
    surface: &mut Surface<'_>,
    cells: &[Cell],
    cols: usize,
    rows: usize,
) -> Result<(), AdapterError> {
    let need = cols.saturating_mul(rows);
    if cells.len() < need {
        return Err(AdapterError::GridTooShort {
            need,
            got: cells.len(),
        });
    }
    draw_grid_with(surface, cols, rows, |x, y| cells[y * cols + x])
}

/// As [`draw_grid`], but the cells are produced on demand instead of being
/// supplied as a contiguous slice.
///
/// A caller whose grid is not already in this crate's `Cell` layout — a kernel
/// storing a byte per cell, say — would otherwise have to materialise a whole
/// converted grid to call `draw_grid`. For an 80x25 terminal that is a 16 KiB
/// temporary, which is not a thing to put on a kernel stack. This form lets the
/// conversion happen one cell at a time and allocates nothing.
pub fn draw_grid_with<F>(
    surface: &mut Surface<'_>,
    cols: usize,
    rows: usize,
    cell_at: F,
) -> Result<(), AdapterError>
where
    F: Fn(usize, usize) -> Cell,
{
    let (cell_w, cell_h) = cell_size(surface, cols, rows)?;
    for y in 0..rows {
        for x in 0..cols {
            draw_cell(
                surface,
                x * cell_w,
                y * cell_h,
                cell_w,
                cell_h,
                &cell_at(x, y),
            );
        }
    }
    Ok(())
}

/// Build a surface over `dst` for `target` and draw the grid into it.
///
/// This is the one call a descriptor-driven adapter needs. It is the whole of
/// `kernel/src/desktop/terminal.rs::render`'s job, minus the cell conversion.
///
/// The surface is built in **`target.format`**, so the buffer this writes is
/// already in the device's byte order and the subsequent copy to device memory
/// is a word-for-word transfer with no conversion — the property §2.2 of the
/// specification calls the blit contract. Building the buffer in a *fixed*
/// format and copying it into a differently-formatted device is the channel
/// swap this module exists to prevent; [`blit`] is the correct tool for that
/// case.
pub fn render_grid(
    dst: &mut [u32],
    target: Target,
    cells: &[Cell],
    cols: usize,
    rows: usize,
) -> Result<(), AdapterError> {
    let mut surface = Surface::new(
        dst,
        target.width,
        target.height,
        target.stride,
        target.format,
    )?;
    draw_grid(&mut surface, cells, cols, rows)
}

/// A source region in ordinary memory, for [`blit`].
#[derive(Clone, Copy, Debug)]
pub struct Source<'a> {
    /// The words, at least `stride * height` of them.
    pub words: &'a [u32],
    /// Distance between row starts, in pixels.
    pub stride: usize,
    /// Visible width, in pixels.
    pub width: usize,
    /// Visible height, in pixels.
    pub height: usize,
    /// The byte order the words are in.
    pub format: PixelFormat,
}

impl<'a> Source<'a> {
    /// A source view over `words`.
    pub const fn new(
        words: &'a [u32],
        stride: usize,
        width: usize,
        height: usize,
        format: PixelFormat,
    ) -> Self {
        Self {
            words,
            stride,
            width,
            height,
            format,
        }
    }
}

/// Copy `src` into `dst` at `(dst_x, dst_y)`, **converting the pixel format**
/// when the two differ.
///
/// When `src.format == target.format` this is a word-for-word copy and no
/// conversion is performed. When they differ each word is re-expressed through
/// [`PixelFormat::convert`], so colour is preserved and the fourth byte is
/// re-derived from the destination — `Bgra8888`'s alpha `0xFF` does not leak
/// into a GOP format's reserved byte.
///
/// Both sides are ordinary memory. The destination is clipped to the target's
/// visible window and stride padding is never written, exactly as
/// [`Surface`](crate::Surface) guarantees; the source is read through its own
/// stride and its visible window only.
///
/// Returns the number of pixels written, so a caller can tell "clipped to
/// nothing" from "copied nothing".
pub fn blit(
    dst: &mut [u32],
    target: Target,
    dst_x: usize,
    dst_y: usize,
    src: &Source<'_>,
) -> Result<usize, AdapterError> {
    let mut surface = Surface::new(
        dst,
        target.width,
        target.height,
        target.stride,
        target.format,
    )?;

    // The destination window, intersected with the source's own bounds.
    if dst_x >= surface.width() || dst_y >= surface.height() {
        return Ok(0);
    }
    let w = src.width.min(surface.width() - dst_x);
    let h = src.height.min(surface.height() - dst_y);

    // Refuse a source that cannot supply the region it claims, rather than
    // reading past it.
    let src_need = src.stride.saturating_mul(src.height);
    if src.words.len() < src_need || src.width > src.stride {
        return Err(AdapterError::GridTooShort {
            need: src_need,
            got: src.words.len(),
        });
    }

    let same = src.format == target.format;
    let mut written = 0usize;
    for row in 0..h {
        let src_base = row * src.stride;
        for col in 0..w {
            let word = src.words[src_base + col];
            let word = if same {
                word
            } else {
                src.format.convert(word, target.format)
            };
            if surface.set_pixel(dst_x + col, dst_y + row, word) {
                written += 1;
            }
        }
    }
    Ok(written)
}
