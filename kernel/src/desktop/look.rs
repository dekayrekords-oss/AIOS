//! DESKTOP-6 — the desktop's palette, frame metrics and text.
//!
//! Pure by construction: no device, no allocation and no global. Everything
//! here draws into an [`aios_text_render::Surface`] the caller owns, so the
//! whole look is host-testable through `#[path]` in `xtask` (the pattern
//! `kernel/src/graphics/surface.rs` already uses) and a preview frame can be
//! rendered without QEMU.
//!
//! **What this module is not.** The window manager (`super::wm`) owns the
//! frames, the wallpaper and the cursor sprite, and paints them itself; an
//! earlier revision of this file carried reference painters for all three and
//! they were duplicated code that could drift. What is left here is what the
//! window manager cannot own: the colours it is handed ([`Look`], with
//! [`Look::wm_theme`] and [`Look::wm_wallpaper`] doing the handing), the
//! metrics the session lays out with, and the text drawing the session's own
//! surfaces need.
//!
//! Colours are 24-bit [`Rgb`] and are packed for the surface's own
//! [`PixelFormat`] at draw time, never for a fixed one: a channel swap is the
//! one bug this module must not be able to have.

use aios_text_render::{glyph_or_fallback, PixelFormat, Surface, GLYPH_W};

use super::wm;

#[path = "meow_art.rs"]
pub mod art;

/// A 24-bit colour, independent of the pixel format.
///
/// The same three channels as `wm::Rgb`; [`Look::wm_theme`] converts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgb {
    /// Red channel.
    pub r: u8,
    /// Green channel.
    pub g: u8,
    /// Blue channel.
    pub b: u8,
}

impl Rgb {
    /// Black.
    pub const BLACK: Rgb = Rgb::rgb(0, 0, 0);
    /// White.
    pub const WHITE: Rgb = Rgb::rgb(255, 255, 255);

    /// A colour from its three channels.
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    /// This colour as a pixel word in `format`.
    pub const fn to_pixel(self, format: PixelFormat) -> u32 {
        format.pack(self.r, self.g, self.b)
    }

    /// This colour as the window manager's own colour type.
    pub const fn to_wm(self) -> wm::Rgb {
        wm::Rgb::rgb(self.r, self.g, self.b)
    }
}

// ---------------------------------------------------------------------------
// Metrics
// ---------------------------------------------------------------------------

/// Height of the top bar, in pixels.
pub const BAR_H: usize = 28;

/// Gap between the bar and the windows below it, and between two windows.
pub const GAP: usize = 12;

/// Pixels one glyph cell of the 8x8 font occupies at scale 1.
pub const GLYPH_PX: usize = GLYPH_W;

// ---------------------------------------------------------------------------
// Palette
// ---------------------------------------------------------------------------

/// Every colour the desktop paints with.
///
/// The eight fields the window manager's `Theme` has are here alongside the
/// session's own (bar text, terminal, gauges), so a variant is a whole `Look`
/// value rather than a scatter of constants that can drift apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Look {
    /// Top row of the wallpaper gradient.
    pub wallpaper_top: Rgb,
    /// Bottom row of the wallpaper gradient.
    pub wallpaper_bottom: Rgb,
    /// Top bar background.
    pub bar_bg: Rgb,
    /// Top bar primary text (session name, clock).
    pub bar_fg: Rgb,
    /// Top bar secondary text (CPU, memory).
    pub bar_dim: Rgb,
    /// Accent: the bar's marker square, the info window's heading.
    pub bar_accent: Rgb,
    /// Title bar of an unfocused window.
    pub title_bg: Rgb,
    /// Title bar of the focused window.
    pub title_bg_focused: Rgb,
    /// Title text.
    pub title_fg: Rgb,
    /// Border of an unfocused window.
    pub border: Rgb,
    /// Border of the focused window.
    pub border_focused: Rgb,
    /// Client area background, painted before a window's own pixels.
    pub client_bg: Rgb,
    /// Body text in a window.
    pub text_fg: Rgb,
    /// Secondary text in a window.
    pub text_dim: Rgb,
    /// Terminal window background. Black, because the text grid paints the
    /// 16-colour palette's index 0 behind every cell and a padding strip that
    /// disagreed with it would frame the grid in a visibly different black.
    pub term_bg: Rgb,
    /// Terminal cursor and prompt colour.
    pub prompt_fg: Rgb,
    /// Background of a gauge's empty part.
    pub gauge_bg: Rgb,
    /// Fill of a gauge's used part.
    pub gauge_fg: Rgb,
    /// Cursor sprite outline.
    pub cursor_outline: Rgb,
    /// Cursor sprite fill.
    pub cursor_fill: Rgb,
}

impl Look {
    /// The look MEOW OS boots with: warm alabaster paper surfaces, slate
    /// inactive chrome, terracotta focus/accent, black terminal with sage
    /// cursor, and the multi-layered warm dawn mountain-lake wallpaper.
    pub const DEFAULT: Look = Look {
        wallpaper_top: Rgb::rgb(61, 93, 126),
        wallpaper_bottom: Rgb::rgb(19, 27, 38),
        bar_bg: Rgb::rgb(250, 247, 242),
        bar_fg: Rgb::rgb(28, 27, 25),
        bar_dim: Rgb::rgb(84, 80, 73),
        bar_accent: Rgb::rgb(184, 74, 39),
        title_bg: Rgb::rgb(205, 211, 220),
        title_bg_focused: Rgb::rgb(244, 239, 230),
        title_fg: Rgb::rgb(28, 27, 25),
        border: Rgb::rgb(98, 112, 132),
        border_focused: Rgb::rgb(184, 74, 39),
        client_bg: Rgb::rgb(251, 249, 245),
        text_fg: Rgb::rgb(28, 27, 25),
        text_dim: Rgb::rgb(88, 83, 76),
        term_bg: Rgb::BLACK,
        prompt_fg: Rgb::rgb(108, 201, 159),
        gauge_bg: Rgb::rgb(228, 221, 210),
        gauge_fg: Rgb::rgb(184, 74, 39),
        cursor_outline: Rgb::rgb(19, 27, 38),
        cursor_fill: Rgb::rgb(251, 249, 245),
    };

    /// The window manager's theme for this look.
    pub const fn wm_theme(&self) -> wm::Theme {
        wm::Theme {
            title_bg: self.title_bg.to_wm(),
            title_bg_focused: self.title_bg_focused.to_wm(),
            title_fg: self.title_fg.to_wm(),
            border: self.border.to_wm(),
            border_focused: self.border_focused.to_wm(),
            client_bg: self.client_bg.to_wm(),
            cursor_outline: self.cursor_outline.to_wm(),
            cursor_fill: self.cursor_fill.to_wm(),
        }
    }

    /// The window manager's wallpaper for this look: the warm dawn landscape
    /// for [`Look::DEFAULT`], or a vertical gradient from
    /// [`Look::wallpaper_top`] to [`Look::wallpaper_bottom`] when customised.
    pub const fn wm_wallpaper(&self) -> wm::Wallpaper {
        if self.wallpaper_top.r == Self::DEFAULT.wallpaper_top.r
            && self.wallpaper_top.g == Self::DEFAULT.wallpaper_top.g
            && self.wallpaper_top.b == Self::DEFAULT.wallpaper_top.b
            && self.wallpaper_bottom.r == Self::DEFAULT.wallpaper_bottom.r
            && self.wallpaper_bottom.g == Self::DEFAULT.wallpaper_bottom.g
            && self.wallpaper_bottom.b == Self::DEFAULT.wallpaper_bottom.b
        {
            wm::Wallpaper::DawnLandscape
        } else {
            wm::Wallpaper::VerticalGradient {
                top: self.wallpaper_top.to_wm(),
                bottom: self.wallpaper_bottom.to_wm(),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Text
// ---------------------------------------------------------------------------

/// Width in pixels of `s` drawn at `scale` pixels per font pixel.
pub fn text_width(s: &str, scale: usize) -> usize {
    s.chars()
        .count()
        .saturating_mul(GLYPH_W)
        .saturating_mul(scale)
}

/// Draw `s` with its top-left corner at `(x, y)`, `scale` pixels per font
/// pixel, in `color`.
///
/// Every write goes through [`Surface::fill_rect`], which clips, so a string
/// that runs off the surface is truncated rather than writing out of bounds.
/// A `scale` of 0 draws nothing.
pub fn draw_text(surface: &mut Surface<'_>, x: usize, y: usize, s: &str, color: Rgb, scale: usize) {
    if scale == 0 {
        return;
    }
    let px = color.to_pixel(surface.format());
    for (i, c) in s.chars().enumerate() {
        let glyph = glyph_or_fallback(c);
        let ox = x.saturating_add(i.saturating_mul(GLYPH_W).saturating_mul(scale));
        for (gy, row) in glyph.iter().enumerate() {
            if *row == 0 {
                continue;
            }
            for gx in 0..GLYPH_W {
                if row & (1 << gx) == 0 {
                    continue;
                }
                surface.fill_rect(
                    ox.saturating_add(gx.saturating_mul(scale)),
                    y.saturating_add(gy.saturating_mul(scale)),
                    scale,
                    scale,
                    px,
                );
            }
        }
    }
}

/// A fixed-capacity ASCII text buffer: the desktop's labels are built without
/// allocating, so a line of text never needs the heap.
///
/// Writes past the capacity are dropped, so a caller cannot overrun the buffer
/// by feeding it a number wider than it planned for; the text is truncated
/// instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextBuf<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> Default for TextBuf<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> TextBuf<N> {
    /// An empty buffer.
    pub const fn new() -> Self {
        Self {
            buf: [0; N],
            len: 0,
        }
    }

    /// The text written so far.
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }

    /// Append one byte, or nothing when the buffer is full.
    pub fn push_byte(&mut self, byte: u8) {
        if self.len < N {
            self.buf[self.len] = byte;
            self.len += 1;
        }
    }

    /// Append `s`, truncated at the capacity.
    pub fn push_str(&mut self, s: &str) {
        for byte in s.bytes() {
            self.push_byte(byte);
        }
    }

    /// Append `v` in decimal.
    pub fn push_dec(&mut self, v: u64) {
        let mut digits = [0u8; 20];
        let mut n = v;
        let mut i = digits.len();
        loop {
            i -= 1;
            digits[i] = b'0' + (n % 10) as u8;
            n /= 10;
            if n == 0 {
                break;
            }
        }
        for &d in &digits[i..] {
            self.push_byte(d);
        }
    }

    /// Append `v` as exactly two digits; `100` and above read `99`.
    pub fn push_2d(&mut self, v: u8) {
        let v = v.min(99);
        self.push_byte(b'0' + v / 10);
        self.push_byte(b'0' + v % 10);
    }

    /// Append `HH:MM:SS`. Hours saturate at 99; minutes and seconds are taken
    /// modulo 60, so a caller cannot print `00:75:00`.
    pub fn push_hms(&mut self, hours: u64, minutes: u8, seconds: u8) {
        self.push_2d(hours.min(99) as u8);
        self.push_byte(b':');
        self.push_2d(minutes % 60);
        self.push_byte(b':');
        self.push_2d(seconds % 60);
    }
}
