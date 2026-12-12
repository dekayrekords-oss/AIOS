//! Validated surface contract and drawing primitives.
//!
//! Provides bounds-checked 2D raster operations over a linear framebuffer.
//! Intended as the foundation contract for Workbuddy's text/glyph renderer
//! and terminal emulator, while leaving font rasterization and windowing in
//! Workbuddy's lane.

use super::framebuffer::{FramebufferDescriptor, PixelFormat};

/// 24-bit RGB color representation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Color {
    pub const BLACK: Self = Self { r: 0, g: 0, b: 0 };
    pub const WHITE: Self = Self {
        r: 255,
        g: 255,
        b: 255,
    };
    pub const RED: Self = Self { r: 255, g: 0, b: 0 };
    pub const GREEN: Self = Self { r: 0, g: 255, b: 0 };
    pub const BLUE: Self = Self { r: 0, g: 0, b: 255 };
    pub const YELLOW: Self = Self {
        r: 255,
        g: 255,
        b: 0,
    };
    pub const CYAN: Self = Self {
        r: 0,
        g: 255,
        b: 255,
    };
    pub const MAGENTA: Self = Self {
        r: 255,
        g: 0,
        b: 255,
    };
    pub const GRAY: Self = Self {
        r: 128,
        g: 128,
        b: 128,
    };
    pub const DARK_GRAY: Self = Self {
        r: 32,
        g: 32,
        b: 32,
    };
    pub const LIGHT_GRAY: Self = Self {
        r: 192,
        g: 192,
        b: 192,
    };

    /// Create a color from RGB components.
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    /// Convert color to the 32-bit pixel value expected by the specified PixelFormat.
    #[inline]
    pub const fn to_pixel_val(self, format: PixelFormat) -> u32 {
        match format {
            PixelFormat::Rgb => {
                // Byte 0: R, Byte 1: G, Byte 2: B, Byte 3: 0 (Little Endian u32: 0x00_BB_GG_RR)
                (self.r as u32) | ((self.g as u32) << 8) | ((self.b as u32) << 16)
            }
            PixelFormat::Bgr => {
                // Byte 0: B, Byte 1: G, Byte 2: R, Byte 3: 0 (Little Endian u32: 0x00_RR_GG_BB)
                (self.b as u32) | ((self.g as u32) << 8) | ((self.r as u32) << 16)
            }
        }
    }
}

/// A source sub-rectangle inside a stride-padded pixel buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubRect {
    /// First source column.
    pub x: usize,
    /// First source row.
    pub y: usize,
    /// Width in pixels.
    pub w: usize,
    /// Height in pixels.
    pub h: usize,
}

impl SubRect {
    /// A sub-rectangle of `w` by `h` pixels with its top-left at `(x, y)`.
    pub const fn new(x: usize, y: usize, w: usize, h: usize) -> Self {
        Self { x, y, w, h }
    }
}

/// A validated, bounds-checked rendering surface over a linear framebuffer.
pub struct FramebufferSurface<'a> {
    desc: &'a FramebufferDescriptor,
    buffer: *mut u8,
}

impl<'a> FramebufferSurface<'a> {
    /// Wrap a validated descriptor and an identity-mapped buffer pointer.
    ///
    /// # Safety
    /// The caller must ensure that `buffer` is mapped and valid for at least `desc.size_bytes`.
    pub unsafe fn new(desc: &'a FramebufferDescriptor, buffer: *mut u8) -> Self {
        Self { desc, buffer }
    }

    /// Visible width in pixels.
    pub fn width(&self) -> usize {
        self.desc.width
    }

    /// Visible height in pixels.
    pub fn height(&self) -> usize {
        self.desc.height
    }

    /// Scanline stride in pixels.
    pub fn stride(&self) -> usize {
        self.desc.stride
    }

    /// Pixel format (RGB32 or BGR32).
    pub fn format(&self) -> PixelFormat {
        self.desc.format
    }

    /// Access the underlying validated descriptor.
    pub fn descriptor(&self) -> &FramebufferDescriptor {
        self.desc
    }

    /// Raw pointer to the start of the framebuffer memory.
    pub fn raw_ptr(&self) -> *mut u8 {
        self.buffer
    }

    /// Write a single pixel with strict bounds checking.
    #[inline]
    pub fn put_pixel(&mut self, x: usize, y: usize, color: Color) {
        if x >= self.desc.width || y >= self.desc.height {
            return;
        }
        let pixel_val = color.to_pixel_val(self.desc.format);
        let offset = (y * self.desc.stride + x) * 4;
        unsafe {
            let ptr = self.buffer.add(offset) as *mut u32;
            core::ptr::write_volatile(ptr, pixel_val);
        }
    }

    /// Clear the entire visible surface to `color`.
    pub fn clear(&mut self, color: Color) {
        let pixel_val = color.to_pixel_val(self.desc.format);
        let width = self.desc.width;
        let height = self.desc.height;
        let stride = self.desc.stride;

        for y in 0..height {
            let row_offset = y * stride * 4;
            for x in 0..width {
                let offset = row_offset + x * 4;
                unsafe {
                    let ptr = self.buffer.add(offset) as *mut u32;
                    core::ptr::write_volatile(ptr, pixel_val);
                }
            }
        }
    }

    /// Fill an axis-aligned rectangle with `color`, safely clipped to visible dimensions.
    pub fn fill_rect(&mut self, x: usize, y: usize, w: usize, h: usize, color: Color) {
        if x >= self.desc.width || y >= self.desc.height || w == 0 || h == 0 {
            return;
        }
        let max_x = (x.saturating_add(w)).min(self.desc.width);
        let max_y = (y.saturating_add(h)).min(self.desc.height);
        let pixel_val = color.to_pixel_val(self.desc.format);
        let stride = self.desc.stride;

        for cur_y in y..max_y {
            let row_offset = cur_y * stride * 4;
            for cur_x in x..max_x {
                let offset = row_offset + cur_x * 4;
                unsafe {
                    let ptr = self.buffer.add(offset) as *mut u32;
                    core::ptr::write_volatile(ptr, pixel_val);
                }
            }
        }
    }

    /// Read a single pixel from the linear framebuffer using volatile reads.
    #[inline]
    pub fn get_pixel(&self, x: usize, y: usize) -> Option<Color> {
        if x >= self.desc.width || y >= self.desc.height {
            return None;
        }
        let offset = (y * self.desc.stride + x) * 4;
        let pixel_val = unsafe {
            let ptr = self.buffer.add(offset) as *const u32;
            core::ptr::read_volatile(ptr)
        };
        match self.desc.format {
            PixelFormat::Rgb => Some(Color::rgb(
                (pixel_val & 0xFF) as u8,
                ((pixel_val >> 8) & 0xFF) as u8,
                ((pixel_val >> 16) & 0xFF) as u8,
            )),
            PixelFormat::Bgr => Some(Color::rgb(
                ((pixel_val >> 16) & 0xFF) as u8,
                ((pixel_val >> 8) & 0xFF) as u8,
                (pixel_val & 0xFF) as u8,
            )),
        }
    }

    /// Blit a sub-rectangle from a host/DRAM buffer to the linear framebuffer using volatile writes.
    ///
    /// Copies `rect.w` by `rect.h` pixels starting at `(rect.x, rect.y)` in the source buffer
    /// (with scanline stride `src_stride`) to `(dst_x, dst_y)` on the visible display.
    /// Safely clipped to both source buffer and visible screen bounds. Stride padding is untouched.
    /// Returns the number of pixels transferred.
    pub fn blit_subrect(
        &mut self,
        src: &[u32],
        src_stride: usize,
        rect: SubRect,
        dst_x: usize,
        dst_y: usize,
    ) -> usize {
        let SubRect {
            x: sub_x,
            y: sub_y,
            w: sub_w,
            h: sub_h,
        } = rect;
        if src.is_empty()
            || src_stride == 0
            || dst_x >= self.desc.width
            || dst_y >= self.desc.height
            || sub_w == 0
            || sub_h == 0
            || sub_x >= src_stride
        {
            return 0;
        }

        let copy_w = sub_w
            .min(src_stride.saturating_sub(sub_x))
            .min(self.desc.width.saturating_sub(dst_x));
        let copy_h = sub_h.min(self.desc.height.saturating_sub(dst_y));
        if copy_w == 0 || copy_h == 0 {
            return 0;
        }

        let dst_stride = self.desc.stride;
        let mut transferred = 0usize;

        for row in 0..copy_h {
            let Some(src_row) = sub_y.checked_add(row) else {
                break;
            };
            let Some(src_row_prod) = src_row.checked_mul(src_stride) else {
                break;
            };
            let Some(src_row_start) = src_row_prod.checked_add(sub_x) else {
                break;
            };

            let Some(dst_row) = dst_y.checked_add(row) else {
                break;
            };
            let Some(dst_row_prod) = dst_row.checked_mul(dst_stride) else {
                break;
            };
            let Some(dst_row_pixel) = dst_row_prod.checked_add(dst_x) else {
                break;
            };
            let Some(dst_row_offset) = dst_row_pixel.checked_mul(4) else {
                break;
            };

            for col in 0..copy_w {
                let Some(src_idx) = src_row_start.checked_add(col) else {
                    break;
                };
                if src_idx < src.len() {
                    let pixel_val = src[src_idx];
                    let Some(col_byte_offset) = col.checked_mul(4) else {
                        break;
                    };
                    let Some(dst_offset) = dst_row_offset.checked_add(col_byte_offset) else {
                        break;
                    };
                    // Independent destination buffer bounds verification against physical extent
                    if dst_offset
                        .checked_add(4)
                        .is_some_and(|end| end <= self.desc.size_bytes)
                    {
                        unsafe {
                            let ptr = self.buffer.add(dst_offset) as *mut u32;
                            core::ptr::write_volatile(ptr, pixel_val);
                        }
                        transferred += 1;
                    }
                }
            }
        }
        transferred
    }

    /// Blit a contiguous range of rows from a host/DRAM buffer to the linear framebuffer.
    ///
    /// `run` selects the source rows; the destination row is offset by `run.y`, so a
    /// run starting at source row N lands at `dst_y + N`.
    #[inline]
    pub fn blit_rows(
        &mut self,
        src: &[u32],
        src_stride: usize,
        run: SubRect,
        dst_x: usize,
        dst_y: usize,
    ) -> usize {
        self.blit_subrect(src, src_stride, run, dst_x, dst_y + run.y)
    }

    /// Blit a rectangular pixel region from a host/DRAM buffer to the linear framebuffer using volatile writes.
    ///
    /// The source buffer is interpreted as packed 32-bit pixel words matching the target format.
    /// Clipped safely to visible bounds; stride padding is never touched.
    /// Returns the number of pixels transferred.
    #[inline]
    pub fn blit_rect(
        &mut self,
        src: &[u32],
        src_stride: usize,
        src_w: usize,
        src_h: usize,
        dst_x: usize,
        dst_y: usize,
    ) -> usize {
        self.blit_subrect(
            src,
            src_stride,
            SubRect::new(0, 0, src_w, src_h),
            dst_x,
            dst_y,
        )
    }

    /// Clear a specific rectangular region to `color`.
    #[inline]
    pub fn clear_rect(&mut self, x: usize, y: usize, w: usize, h: usize, color: Color) {
        self.fill_rect(x, y, w, h, color);
    }

    /// Render a minimal diagnostic pattern to verify the mapping, resolution, and color format.
    ///
    /// Verifies:
    /// 1. Outer screen edges: 4px white border touching (0,0) and (width-1, height-1).
    /// 2. Color fidelity: SMPTE standard 8-bar test (White, Yellow, Cyan, Green, Magenta, Red, Blue, Black).
    /// 3. Grayscale ramp: 16 discrete levels testing DAC linearity and contrast.
    /// 4. Primary separation: Discrete pure Red, Green, and Blue bars confirming channel wiring.
    pub fn draw_diagnostic_pattern(&mut self) {
        let w = self.desc.width;
        let h = self.desc.height;
        if w < 100 || h < 100 {
            return;
        }

        // 1. Dark gray background
        self.clear(Color::DARK_GRAY);

        // 2. White outer border (4px) touching exact visible edges
        let border = 4;
        self.fill_rect(0, 0, w, border, Color::WHITE);
        self.fill_rect(0, h.saturating_sub(border), w, border, Color::WHITE);
        self.fill_rect(0, 0, border, h, Color::WHITE);
        self.fill_rect(w.saturating_sub(border), 0, border, h, Color::WHITE);

        // 3. SMPTE 8-color test bars in upper half
        let margin_x = border + 12;
        let margin_y = border + 12;
        let bars_w = w.saturating_sub(margin_x * 2);
        let bars_h = (h / 2).saturating_sub(margin_y);

        let colors = [
            Color::WHITE,
            Color::YELLOW,
            Color::CYAN,
            Color::GREEN,
            Color::MAGENTA,
            Color::RED,
            Color::BLUE,
            Color::BLACK,
        ];
        let num_bars = colors.len();
        let bar_width = bars_w / num_bars;

        for (i, &col) in colors.iter().enumerate() {
            let bx = margin_x + i * bar_width;
            let bw = if i == num_bars - 1 {
                bars_w.saturating_sub(i * bar_width)
            } else {
                bar_width
            };
            self.fill_rect(bx, margin_y, bw, bars_h, col);
        }

        // 4. Grayscale ramp (16 steps)
        let gray_y = margin_y + bars_h + 12;
        let gray_h = (h / 8).max(12);
        let num_steps = 16;
        let step_w = bars_w / num_steps;

        for i in 0..num_steps {
            let level = ((i * 255) / (num_steps - 1)) as u8;
            let gx = margin_x + i * step_w;
            let gw = if i == num_steps - 1 {
                bars_w.saturating_sub(i * step_w)
            } else {
                step_w
            };
            self.fill_rect(gx, gray_y, gw, gray_h, Color::rgb(level, level, level));
        }

        // 5. RGB primary channel swatches
        let rgb_y = gray_y + gray_h + 12;
        let remaining_h = h.saturating_sub(rgb_y + margin_y);
        let rgb_h = remaining_h / 3;
        if rgb_h >= 4 {
            self.fill_rect(margin_x, rgb_y, bars_w, rgb_h, Color::RED);
            self.fill_rect(margin_x, rgb_y + rgb_h, bars_w, rgb_h, Color::GREEN);
            self.fill_rect(margin_x, rgb_y + rgb_h * 2, bars_w, rgb_h, Color::BLUE);
        }
    }
}
