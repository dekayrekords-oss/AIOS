//! Viewport layout contract, bounded glyph scaling, and presentation damage tracking.
//!
//! Provides deterministic geometry calculation for mapping character grids onto
//! linear framebuffers of arbitrary resolution. Supports bounded integer glyph scaling,
//! margins, remainder padding, and dirty region tracking for efficient presentation.

/// Errors occurring during viewport layout calculation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewportError {
    /// Screen width or height is zero, or grid has zero rows/columns.
    ZeroDimension,
    /// Stride in pixels is smaller than the screen width.
    StrideSmallerThanWidth { width: usize, stride: usize },
    /// Screen is too small to fit the grid even at 1:1 scale with minimum margins.
    DisplayTooSmall {
        screen_w: usize,
        screen_h: usize,
        min_w: usize,
        min_h: usize,
    },
    /// Coordinate or dimension arithmetic overflowed `usize`.
    ArithmeticOverflow,
}

/// Minimum margin required on each side of the grid, in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridMargins {
    /// Left and right margin in pixels.
    pub x: usize,
    /// Top and bottom margin in pixels.
    pub y: usize,
}

/// A validated viewport layout defining how a character grid maps onto a display.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Viewport {
    /// Total visible screen width in pixels.
    pub screen_w: usize,
    /// Total visible screen height in pixels.
    pub screen_h: usize,
    /// Scanline stride in pixels (including padding).
    pub stride: usize,
    /// Terminal grid columns.
    pub cols: usize,
    /// Terminal grid rows.
    pub rows: usize,
    /// Bounded integer glyph scale factor (>= 1).
    pub scale: usize,
    /// Pixel width of each character cell (`8 * scale`).
    pub cell_w: usize,
    /// Pixel height of each character cell (`8 * scale`).
    pub cell_h: usize,
    /// Total pixel width of the active console area (`cols * cell_w`).
    pub pix_w: usize,
    /// Total pixel height of the active console area (`rows * cell_h`).
    pub pix_h: usize,
    /// Horizontal screen offset for console top-left corner.
    pub offset_x: usize,
    /// Vertical screen offset for console top-left corner.
    pub offset_y: usize,
    /// Left and right margin in pixels.
    pub margin_x: usize,
    /// Top and bottom margin in pixels.
    pub margin_y: usize,
}

impl Viewport {
    /// Base font glyph width in pixels (aios-text-render font).
    pub const GLYPH_W: usize = 8;
    /// Base font glyph height in pixels (aios-text-render font).
    pub const GLYPH_H: usize = 8;

    /// Compute an optimal, bounded viewport layout for a given display geometry and grid.
    ///
    /// # Arguments
    /// - `screen_w`: Visible screen width in pixels
    /// - `screen_h`: Visible screen height in pixels
    /// - `stride`: Scanline stride in pixels
    /// - `cols`: Terminal grid column count (e.g. 80)
    /// - `rows`: Terminal grid row count (e.g. 24 or 25)
    /// - `margins`: Minimum horizontal and vertical margin required on each side
    /// - `max_scale`: Maximum allowed integer scale factor (e.g. 2 or 4)
    pub fn compute(
        screen_w: usize,
        screen_h: usize,
        stride: usize,
        cols: usize,
        rows: usize,
        margins: GridMargins,
        max_scale: usize,
    ) -> Result<Self, ViewportError> {
        let GridMargins {
            x: min_margin_x,
            y: min_margin_y,
        } = margins;
        if screen_w == 0 || screen_h == 0 || cols == 0 || rows == 0 {
            return Err(ViewportError::ZeroDimension);
        }
        if stride < screen_w {
            return Err(ViewportError::StrideSmallerThanWidth {
                width: screen_w,
                stride,
            });
        }

        let base_w = cols
            .checked_mul(Self::GLYPH_W)
            .ok_or(ViewportError::ArithmeticOverflow)?;
        let base_h = rows
            .checked_mul(Self::GLYPH_H)
            .ok_or(ViewportError::ArithmeticOverflow)?;

        let min_w = base_w
            .checked_add(
                min_margin_x
                    .checked_mul(2)
                    .ok_or(ViewportError::ArithmeticOverflow)?,
            )
            .ok_or(ViewportError::ArithmeticOverflow)?;
        let min_h = base_h
            .checked_add(
                min_margin_y
                    .checked_mul(2)
                    .ok_or(ViewportError::ArithmeticOverflow)?,
            )
            .ok_or(ViewportError::ArithmeticOverflow)?;

        if screen_w < min_w || screen_h < min_h {
            return Err(ViewportError::DisplayTooSmall {
                screen_w,
                screen_h,
                min_w,
                min_h,
            });
        }

        let avail_w = screen_w.saturating_sub(min_margin_x.saturating_mul(2));
        let avail_h = screen_h.saturating_sub(min_margin_y.saturating_mul(2));

        let scale_x = avail_w / base_w;
        let scale_y = avail_h / base_h;
        let target_scale = scale_x.min(scale_y).max(1).min(max_scale.max(1));

        let cell_w = Self::GLYPH_W
            .checked_mul(target_scale)
            .ok_or(ViewportError::ArithmeticOverflow)?;
        let cell_h = Self::GLYPH_H
            .checked_mul(target_scale)
            .ok_or(ViewportError::ArithmeticOverflow)?;

        let pix_w = cols
            .checked_mul(cell_w)
            .ok_or(ViewportError::ArithmeticOverflow)?;
        let pix_h = rows
            .checked_mul(cell_h)
            .ok_or(ViewportError::ArithmeticOverflow)?;

        if pix_w > screen_w || pix_h > screen_h {
            return Err(ViewportError::DisplayTooSmall {
                screen_w,
                screen_h,
                min_w: pix_w,
                min_h: pix_h,
            });
        }

        let rem_x = screen_w.saturating_sub(pix_w);
        let rem_y = screen_h.saturating_sub(pix_h);

        let offset_x = rem_x / 2;
        let offset_y = rem_y / 2;

        Ok(Self {
            screen_w,
            screen_h,
            stride,
            cols,
            rows,
            scale: target_scale,
            cell_w,
            cell_h,
            pix_w,
            pix_h,
            offset_x,
            offset_y,
            margin_x: offset_x,
            margin_y: offset_y,
        })
    }

    /// Number of 32-bit pixel words required for the offscreen console buffer.
    #[inline]
    pub fn required_buffer_words(&self) -> Result<usize, ViewportError> {
        self.pix_w
            .checked_mul(self.pix_h)
            .ok_or(ViewportError::ArithmeticOverflow)
    }
}

/// Tracks the bounding box of modified cells for bounded presentation updates.
///
/// Host-suite scaffolding, not the production path: the console's damage comes
/// from Grok's `aios_ps2kbd::Damage`, which carries the same cell bounding box and
/// converts it with `Damage::pixel_rect`. This independent implementation stays so
/// the host tests can check the cell-to-pixel conversion against a second source,
/// and it is compiled out of the kernel binary so an unused API cannot rot there.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DamageTracker {
    pub min_col: usize,
    pub max_col: usize,
    pub min_row: usize,
    pub max_row: usize,
    pub active: bool,
}

#[cfg(test)]
impl DamageTracker {
    /// Create an empty damage tracker with no pending updates.
    pub const fn new() -> Self {
        Self {
            min_col: usize::MAX,
            max_col: 0,
            min_row: usize::MAX,
            max_row: 0,
            active: false,
        }
    }

    /// Create a damage tracker marking the entire grid as damaged.
    pub const fn full(cols: usize, rows: usize) -> Self {
        Self {
            min_col: 0,
            max_col: cols.saturating_sub(1),
            min_row: 0,
            max_row: rows.saturating_sub(1),
            active: true,
        }
    }

    /// Mark a single cell `(col, row)` as modified.
    pub fn mark_cell(&mut self, col: usize, row: usize) {
        self.min_col = self.min_col.min(col);
        self.max_col = self.max_col.max(col);
        self.min_row = self.min_row.min(row);
        self.max_row = self.max_row.max(row);
        self.active = true;
    }

    /// Mark an entire row as modified across all columns `0..cols`.
    pub fn mark_row(&mut self, row: usize, cols: usize) {
        self.min_col = 0;
        self.max_col = self.max_col.max(cols.saturating_sub(1));
        self.min_row = self.min_row.min(row);
        self.max_row = self.max_row.max(row);
        self.active = true;
    }

    /// Mark the entire grid as modified.
    pub fn mark_all(&mut self, cols: usize, rows: usize) {
        self.min_col = 0;
        self.max_col = cols.saturating_sub(1);
        self.min_row = 0;
        self.max_row = rows.saturating_sub(1);
        self.active = true;
    }

    /// Reset damage tracking after a presentation blit.
    pub fn reset(&mut self) {
        self.min_col = usize::MAX;
        self.max_col = 0;
        self.min_row = usize::MAX;
        self.max_row = 0;
        self.active = false;
    }

    /// Returns `true` if any cells are currently marked damaged.
    #[inline]
    pub fn is_damaged(&self) -> bool {
        self.active
    }

    /// Convert damaged cell bounding box into offscreen pixel rectangle:
    /// `(sub_x, sub_y, sub_w, sub_h)`.
    pub fn to_pixel_rect(self, vp: &Viewport) -> Option<(usize, usize, usize, usize)> {
        if !self.active || self.min_col > self.max_col || self.min_row > self.max_row {
            return None;
        }
        let col_start = self.min_col.min(vp.cols.saturating_sub(1));
        let col_end = self.max_col.min(vp.cols.saturating_sub(1));
        let row_start = self.min_row.min(vp.rows.saturating_sub(1));
        let row_end = self.max_row.min(vp.rows.saturating_sub(1));

        let sub_x = col_start * vp.cell_w;
        let sub_y = row_start * vp.cell_h;
        let sub_w = (col_end - col_start + 1) * vp.cell_w;
        let sub_h = (row_end - row_start + 1) * vp.cell_h;

        Some((sub_x, sub_y, sub_w, sub_h))
    }
}

/// Statistics tracking presentation efficiency and MMIO transfer volume.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PresentationStats {
    /// Number of full-screen or full-console redraw transfers.
    pub full_redraws: usize,
    /// Number of bounded dirty-region or row transfers.
    pub partial_blits: usize,
    /// Total pixels transferred to hardware MMIO across all blits.
    pub pixels_transferred: usize,
    /// Total bytes transferred to hardware MMIO across all blits.
    pub bytes_transferred: usize,
}

impl PresentationStats {
    /// Record a blit operation of `pixel_count` pixels.
    pub fn record_transfer(&mut self, pixel_count: usize, is_full: bool) {
        if is_full {
            self.full_redraws += 1;
        } else {
            self.partial_blits += 1;
        }
        self.pixels_transferred += pixel_count;
        self.bytes_transferred += pixel_count * 4;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compute_1280x800_scale2() {
        // Standard OVMF display 1280x800 with 80x24 grid.
        // 80 * 16 = 1280 (exact width fit at scale 2).
        // 24 * 16 = 384 (fits in 800 with 416 px vertical remainder).
        let vp = Viewport::compute(1280, 800, 1280, 80, 24, GridMargins { x: 0, y: 0 }, 2)
            .expect("layout must succeed");
        assert_eq!(vp.scale, 2);
        assert_eq!(vp.cell_w, 16);
        assert_eq!(vp.cell_h, 16);
        assert_eq!(vp.pix_w, 1280);
        assert_eq!(vp.pix_h, 384);
        assert_eq!(vp.offset_x, 0);
        assert_eq!(vp.offset_y, 208); // (800 - 384) / 2
    }

    #[test]
    fn test_compute_1024x768_scale1() {
        // 1024x768 display cannot fit 80 * 16 = 1280, so scale must fall back to 1.
        let vp = Viewport::compute(1024, 768, 1024, 80, 24, GridMargins { x: 0, y: 0 }, 2)
            .expect("layout must succeed");
        assert_eq!(vp.scale, 1);
        assert_eq!(vp.cell_w, 8);
        assert_eq!(vp.cell_h, 8);
        assert_eq!(vp.pix_w, 640);
        assert_eq!(vp.pix_h, 192);
        assert_eq!(vp.offset_x, (1024 - 640) / 2);
        assert_eq!(vp.offset_y, (768 - 192) / 2);
    }

    #[test]
    fn test_compute_too_small_display_rejected() {
        // 600x400 cannot fit 80 * 8 = 640.
        let err =
            Viewport::compute(600, 400, 600, 80, 24, GridMargins { x: 0, y: 0 }, 2).unwrap_err();
        assert!(matches!(err, ViewportError::DisplayTooSmall { .. }));
    }

    #[test]
    fn test_damage_tracking_single_cell() {
        let vp = Viewport::compute(1280, 800, 1280, 80, 24, GridMargins { x: 0, y: 0 }, 2).unwrap();
        let mut tracker = DamageTracker::new();
        assert!(!tracker.is_damaged());

        tracker.mark_cell(10, 5);
        assert!(tracker.is_damaged());

        let (sub_x, sub_y, sub_w, sub_h) = tracker.to_pixel_rect(&vp).unwrap();
        assert_eq!(sub_x, 10 * 16);
        assert_eq!(sub_y, 5 * 16);
        assert_eq!(sub_w, 16);
        assert_eq!(sub_h, 16);
    }

    #[test]
    fn test_damage_tracking_single_row() {
        let vp = Viewport::compute(1280, 800, 1280, 80, 24, GridMargins { x: 0, y: 0 }, 2).unwrap();
        let mut tracker = DamageTracker::new();
        tracker.mark_row(3, 80);

        let (sub_x, sub_y, sub_w, sub_h) = tracker.to_pixel_rect(&vp).unwrap();
        assert_eq!(sub_x, 0);
        assert_eq!(sub_y, 3 * 16);
        assert_eq!(sub_w, 80 * 16);
        assert_eq!(sub_h, 16);
    }

    #[test]
    fn test_damage_full_mark_all_and_reset_on_both_console_layouts() {
        // The scale-2 OVMF layout and the scale-1 fallback layout of the 80x24 console.
        for (w, h, cell) in [(1280, 800, 16), (1024, 768, 8)] {
            let vp = Viewport::compute(w, h, w, 80, 24, GridMargins { x: 0, y: 0 }, 2).unwrap();
            assert_eq!((vp.cell_w, vp.cell_h), (cell, cell));
            let whole = Some((0, 0, vp.pix_w, vp.pix_h));

            let full = DamageTracker::full(vp.cols, vp.rows);
            assert!(full.is_damaged());
            assert_eq!(full.to_pixel_rect(&vp), whole);

            // mark_all widens an existing single-cell box to the whole grid.
            let mut tracker = DamageTracker::new();
            tracker.mark_cell(10, 5);
            tracker.mark_all(vp.cols, vp.rows);
            assert_eq!(tracker, full);
            assert_eq!(tracker.to_pixel_rect(&vp), whole);

            // reset returns to the empty tracker: nothing to present.
            tracker.reset();
            assert_eq!(tracker, DamageTracker::new());
            assert!(!tracker.is_damaged());
            assert_eq!(tracker.to_pixel_rect(&vp), None);

            // After a reset, the next mark starts a fresh box rather than
            // extending the old full-grid one.
            tracker.mark_cell(79, 23);
            assert_eq!(tracker.to_pixel_rect(&vp), Some((79 * cell, 23 * cell, cell, cell)));
        }
    }
}
