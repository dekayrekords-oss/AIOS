//! The render target: an explicit, validated pixel buffer.
//!
//! A [`Surface`] is a *view* of a caller-owned `&mut [u32]`. Nothing here
//! allocates and nothing here owns memory: the caller decides where the pixels
//! live (a framebuffer, a test vector, a stack array) and this type decides
//! whether that memory may be written to at all.
//!
//! The contract is deliberately narrow, because the failure it guards against
//! is the one that cannot be caught by reading the pixels afterwards — a write
//! past the end of the buffer:
//!
//! * `width` and `height` are in **pixels** and must be non-zero;
//! * `stride` is the distance between the start of one row and the next, in
//!   **pixels**, and must be `>= width`. `stride > width` is supported and the
//!   padding is never written;
//! * the buffer must hold at least `stride * height` pixels, computed with a
//!   checked multiply so an absurd geometry is refused rather than wrapping;
//! * every write is clipped to the `width x height` window, so a caller may
//!   pass out-of-range coordinates freely.
//!
//! # This is ordinary memory, never device memory
//!
//! `Surface` is built from `&mut [u32]`, and a `&mut [u32]` over MMIO is
//! already unsound to construct — so the type system, not a runtime check, is
//! what keeps a device address out of here. The renderer therefore writes a
//! **shadow buffer in ordinary memory** and a backend copies that buffer into
//! device memory itself, with volatile accesses of its own.
//!
//! The split exists because the two halves want opposite things: the renderer
//! wants to write the same pixel repeatedly while scaling a glyph, which is
//! exactly what a device must *not* be asked to do. Reading back through
//! [`Surface::row`] and letting the device owner decide the write policy keeps
//! every device rule in the device owner's code.
//!
//! See `docs/WORKBUDDY_TEXT_RENDER_20261005.md` for the written interface
//! specification this module implements, including the blit contract with the
//! graphics backend.

/// How a `u32` pixel word is laid out.
///
/// The variants name their **byte order in memory, low address first**. A
/// little-endian `u32` therefore reads back as those bytes in that order, which
/// is the form the arithmetic below is written in.
///
/// Two of these correspond exactly to the UEFI GOP formats the graphics
/// backend reports, so a surface can be built in the *device's* format and the
/// copy to device memory is a word-for-word transfer with no per-pixel
/// conversion:
///
/// | this crate | GOP `PixelFormat` | bytes | LE `u32` |
/// |---|---|---|---|
/// | [`PixelFormat::Bgrx8888`] | `Bgr` | `B, G, R, 0x00` | `0x00RRGGBB` |
/// | [`PixelFormat::Rgbx8888`] | `Rgb` | `R, G, B, 0x00` | `0x00BBGGRR` |
/// | [`PixelFormat::Bgra8888`] | *none* | `B, G, R, 0xFF` | `0xFFRRGGBB` |
///
/// The three differ only in channel order and in the fourth byte. That fourth
/// byte is the one place a silent mismatch can hide, so it is a property of the
/// format ([`PixelFormat::reserved_byte`]) rather than a constant baked into
/// `pack`, and every variant's value is asserted in the tests.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PixelFormat {
    /// Bytes `B, G, R, A` with `A = 0xFF` (opaque): little-endian
    /// `0xAARRGGBB`. This is the format the AIOS framebuffer console already
    /// uses, so a surface written here can be handed to the existing desktop
    /// path unchanged.
    Bgra8888,
    /// Bytes `B, G, R, X` with `X = 0x00`: little-endian `0x00RRGGBB`.
    ///
    /// This is UEFI GOP `PixelFormat::Bgr`, "standard format for OVMF and PC
    /// display hardware" in the graphics backend's own words. It is the format
    /// a real linear framebuffer will almost always report.
    Bgrx8888,
    /// Bytes `R, G, B, X` with `X = 0x00`: little-endian `0x00BBGGRR`.
    ///
    /// This is UEFI GOP `PixelFormat::Rgb`. Compared with
    /// [`PixelFormat::Bgrx8888`] the R and B channels are swapped — the
    /// difference that makes a red bar render blue, and the reason both are
    /// carried rather than one being assumed.
    Rgbx8888,
}

impl PixelFormat {
    /// The format for a UEFI GOP `PixelFormat::Bgr` framebuffer.
    ///
    /// The graphics backend reports `Bgr`/`Rgb` and this crate names its
    /// formats after byte order, so the two enums both say "BGR" while being
    /// different types. That is exactly the seam a channel swap hides in, so
    /// the mapping is written down here once and asserted in
    /// `tests/surface.rs`, rather than being spelled `Bgrx8888` at each call
    /// site where a reader has to re-derive it.
    pub const GOP_BGR: PixelFormat = PixelFormat::Bgrx8888;

    /// The format for a UEFI GOP `PixelFormat::Rgb` framebuffer.
    pub const GOP_RGB: PixelFormat = PixelFormat::Rgbx8888;

    /// Bytes per pixel when the buffer is viewed as bytes.
    pub const fn bytes_per_pixel(self) -> usize {
        4
    }

    /// The fourth byte [`PixelFormat::pack`] writes.
    ///
    /// `0xFF` for [`PixelFormat::Bgra8888`], where the byte is alpha and opaque
    /// is the only sensible default; `0x00` for the two GOP formats, whose
    /// fourth byte is reserved. It is exposed because it is the byte a caller
    /// comparing this crate's output against the backend's arithmetic will
    /// disagree on first, and a caller that knows its device ignores the byte
    /// can say so explicitly instead of discovering it from a diff.
    pub const fn reserved_byte(self) -> u8 {
        match self {
            PixelFormat::Bgra8888 => 0xFF,
            PixelFormat::Bgrx8888 | PixelFormat::Rgbx8888 => 0x00,
        }
    }

    /// Pack three colour channels into a pixel word in this format.
    pub const fn pack(self, r: u8, g: u8, b: u8) -> u32 {
        let fourth = (self.reserved_byte() as u32) << 24;
        match self {
            PixelFormat::Bgra8888 | PixelFormat::Bgrx8888 => {
                fourth | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
            }
            PixelFormat::Rgbx8888 => fourth | ((b as u32) << 16) | ((g as u32) << 8) | (r as u32),
        }
    }

    /// The four channels of a pixel word, as `(r, g, b, fourth_byte)`.
    pub const fn unpack(self, px: u32) -> (u8, u8, u8, u8) {
        match self {
            PixelFormat::Bgra8888 | PixelFormat::Bgrx8888 => (
                ((px >> 16) & 0xFF) as u8,
                ((px >> 8) & 0xFF) as u8,
                (px & 0xFF) as u8,
                ((px >> 24) & 0xFF) as u8,
            ),
            PixelFormat::Rgbx8888 => (
                (px & 0xFF) as u8,
                ((px >> 8) & 0xFF) as u8,
                ((px >> 16) & 0xFF) as u8,
                ((px >> 24) & 0xFF) as u8,
            ),
        }
    }

    /// Re-express a pixel word written for `self` in the format `to`.
    ///
    /// This is the conversion at the format boundary: the colour is preserved
    /// and the fourth byte is re-derived from `to`, so converting
    /// `Bgra8888 -> Bgrx8888` clears alpha rather than carrying `0xFF` into a
    /// reserved byte. The round trip is an identity on colour, but **not** on
    /// the word when the fourth bytes differ — which is the point.
    pub const fn convert(self, px: u32, to: PixelFormat) -> u32 {
        let (r, g, b, _) = self.unpack(px);
        to.pack(r, g, b)
    }
}

/// Why a buffer and a geometry cannot be combined into a surface.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SurfaceError {
    /// `width == 0`: there is no column to write.
    ZeroWidth,
    /// `height == 0`: there is no row to write.
    ZeroHeight,
    /// `stride < width`: rows would overlap and the last row would run past
    /// the pixels the geometry claims.
    StrideTooSmall { stride: usize, width: usize },
    /// `stride * height` overflowed `usize`. Refused rather than wrapped.
    Overflow { stride: usize, height: usize },
    /// The buffer is shorter than the geometry requires.
    BufferTooShort { need: usize, got: usize },
}

/// The number of pixels a `width x height` surface with this `stride` needs.
///
/// Exposed so a caller can size its buffer before it has one, and so the
/// overflow rule can be tested without constructing an impossible buffer.
pub fn required_len(height: usize, stride: usize) -> Result<usize, SurfaceError> {
    stride
        .checked_mul(height)
        .ok_or(SurfaceError::Overflow { stride, height })
}

/// A validated, clipped, packed view of a caller-owned pixel buffer.
#[derive(Debug)]
pub struct Surface<'a> {
    buf: &'a mut [u32],
    width: usize,
    height: usize,
    stride: usize,
    format: PixelFormat,
}

impl<'a> Surface<'a> {
    /// Validate a buffer against a geometry.
    ///
    /// This is the only constructor: a `Surface` cannot exist unless every
    /// rule in the module documentation held when it was made, so every later
    /// write is known to be in bounds.
    pub fn new(
        buf: &'a mut [u32],
        width: usize,
        height: usize,
        stride: usize,
        format: PixelFormat,
    ) -> Result<Self, SurfaceError> {
        if width == 0 {
            return Err(SurfaceError::ZeroWidth);
        }
        if height == 0 {
            return Err(SurfaceError::ZeroHeight);
        }
        if stride < width {
            return Err(SurfaceError::StrideTooSmall { stride, width });
        }
        let need = required_len(height, stride)?;
        if need > buf.len() {
            return Err(SurfaceError::BufferTooShort {
                need,
                got: buf.len(),
            });
        }
        Ok(Self {
            buf,
            width,
            height,
            stride,
            format,
        })
    }

    /// Visible width in pixels.
    pub const fn width(&self) -> usize {
        self.width
    }

    /// Visible height in pixels.
    pub const fn height(&self) -> usize {
        self.height
    }

    /// Row-to-row distance in pixels (`>= width`).
    pub const fn stride(&self) -> usize {
        self.stride
    }

    /// The pixel layout this surface was built for.
    pub const fn format(&self) -> PixelFormat {
        self.format
    }

    /// Pixels in the whole buffer, including any stride padding.
    pub const fn buffer_len(&self) -> usize {
        self.buf.len()
    }

    /// The pixel index of a *visible* coordinate, or `None` if it is outside
    /// the `width x height` window.
    pub fn index(&self, x: usize, y: usize) -> Option<usize> {
        if x >= self.width || y >= self.height {
            return None;
        }
        Some(y * self.stride + x)
    }

    /// Write one pixel. Out-of-range coordinates are clipped, not written.
    ///
    /// Returns whether the pixel was written.
    pub fn set_pixel(&mut self, x: usize, y: usize, color: u32) -> bool {
        match self.index(x, y) {
            Some(i) => {
                self.buf[i] = color;
                true
            }
            None => false,
        }
    }

    /// Read one pixel, or `None` if the coordinate is outside the window.
    pub fn pixel(&self, x: usize, y: usize) -> Option<u32> {
        self.index(x, y).map(|i| self.buf[i])
    }

    /// The visible pixels of row `y` — exactly `width` words, `None` if `y` is
    /// outside the window.
    ///
    /// This is the **read side of the blit boundary**. A backend that owns the
    /// device pointer iterates rows here and performs its own volatile writes;
    /// the renderer never holds, receives or dereferences a device address.
    /// Because the surface is built in the device's own [`PixelFormat`] (see
    /// the correspondence table on that type), that copy is a word-for-word
    /// transfer and needs no conversion.
    ///
    /// The slice covers the visible window only: the stride padding after it is
    /// deliberately not exposed, so a backend cannot accidentally copy padding
    /// into a device that has no padding of its own.
    pub fn row(&self, y: usize) -> Option<&[u32]> {
        if y >= self.height {
            return None;
        }
        let base = y * self.stride;
        Some(&self.buf[base..base + self.width])
    }

    /// The whole buffer as words, **including** stride padding.
    ///
    /// Only for a caller that is copying into a device with the same stride —
    /// a backend blitting into a framebuffer whose `stride` matches this
    /// surface's can copy this in one pass. Prefer [`Surface::row`] otherwise.
    pub fn words(&self) -> &[u32] {
        self.buf
    }

    /// Fill the axis-aligned rectangle `(x, y, w, h)`, clipped to the window.
    ///
    /// The rectangle is intersected with the surface before a single pixel is
    /// written, so `x + w` and `y + h` may exceed the surface — or the whole
    /// rectangle may lie outside it — without any overflow or stray write.
    /// A zero-width or zero-height rectangle writes nothing.
    pub fn fill_rect(&mut self, x: usize, y: usize, w: usize, h: usize, color: u32) {
        let x0 = x.min(self.width);
        let y0 = y.min(self.height);
        let x1 = x.saturating_add(w).min(self.width);
        let y1 = y.saturating_add(h).min(self.height);
        for row in y0..y1 {
            let base = row * self.stride;
            for col in x0..x1 {
                self.buf[base + col] = color;
            }
        }
    }

    /// Fill the whole visible window with one colour.
    ///
    /// Stride padding is left exactly as it was found.
    pub fn clear(&mut self, color: u32) {
        let (w, h) = (self.width, self.height);
        self.fill_rect(0, 0, w, h, color);
    }
}
