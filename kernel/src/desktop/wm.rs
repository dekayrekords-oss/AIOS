//! DESKTOP-1 — kernel compositor + window manager.
//!
//! This file is the **API contract** the rest of the desktop push codes against
//! (DESKTOP-2 mouse/input queue, DESKTOP-3 session + terminal window, DESKTOP-4
//! smoke harness). It is deliberately split in two halves:
//!
//! * [`Compositor`] — the whole window manager as an owned value: screen-sized
//!   back buffer, z-ordered window table, damage list, cursor, wallpaper,
//!   pointer/key routing. Pure: it touches no device, no `crate::` item and no
//!   global, asks its [`PixelAllocator`] for memory only in
//!   [`Compositor::new_with`] and [`Compositor::create_window_with`], and is
//!   therefore host-testable through `#[path]` in `xtask` exactly like
//!   `kernel/src/graphics/surface.rs`.
//! * the free functions at the bottom — the kernel-facing surface
//!   (`create_window`, `handle_pointer`, `handle_key`, `compose`, …) over one
//!   global compositor, so a caller never has to thread a handle through the
//!   shell.
//!
//! ## Threads and locks
//!
//! One owner: the desktop/shell thread on the BSP, the same thread that owns
//! `input::fb`'s console today. Nothing here is IRQ-safe and nothing here
//! takes a lock. The kernel glue (`desktop::compositor`) is what enters
//! `graphics::with_surface`, and it obeys rules G1 (no logging under the
//! framebuffer lock) and G2 (no allocation under it): `compose()` renders into
//! ordinary memory and returns rectangles; the glue only blits.
//!
//! ## Geometry
//!
//! Every rectangle is in **screen pixels**, origin top-left, y down. A window's
//! `rect` is its **outer frame**, border included:
//!
//! ```text
//!   (x, y) ─────────────────────────── w ──────────────────────────┐
//!     │ +----------------------------------------------------------+ │
//!     │ │ border (BORDER px)                                       │ │
//!     │ │  title bar: (x+BORDER, y+BORDER, w-2*BORDER, TITLE_BAR_H) │ │
//!     │ │  client:    (x+BORDER, y+BORDER+TITLE_BAR_H,             │ │
//!     │ │              w-2*BORDER, h-2*BORDER-TITLE_BAR_H)         │ │
//!     │ +----------------------------------------------------------+ │
//!     └─────────────────────────────────────────────────────────────┘
//!   h
//! ```
//!
//! Coordinates are `i32` because a window may be dragged partly off-screen;
//! every draw and every damage rectangle is clipped to the screen, so a
//! negative origin is legal and never writes out of bounds.
//!
//! ## Pixels
//!
//! The back buffer and every window surface are in the **screen's** pixel
//! format (`ScreenInfo::format`, a `aios_text_render::PixelFormat` —
//! `GOP_BGR`/`GOP_RGB`), so the glue's copy to device memory is word-for-word
//! and no channel swap can hide in the compositor. Colours are [`Rgb`];
//! `Rgb::to_pixel` packs them for that format.
//!
//! ## What allocates, and when
//!
//! [`Compositor::new_with`] asks the allocator for the back buffer once;
//! `create_window_with` asks it for that window's client surface once, and
//! `destroy_window` gives it back. **Nothing else allocates**: damage is a
//! fixed array, the key queues are `aios_ps2kbd`'s fixed rings, and
//! [`compose`](Compositor::compose) writes pixels only. A window that would
//! need more than [`MAX_WINDOW_PIXELS`] is refused with
//! [`WmError::OutOfMemory`] before anything is allocated; a smaller request
//! that the kernel allocator cannot serve aborts in the allocator, because
//! there is no fallible allocation in this tree.

use alloc::string::String;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};

use aios_ps2kbd::{EventQueue, Key, KeyEvent};
use aios_text_render::{glyph_or_fallback, PixelFormat, Surface, GLYPH_H, GLYPH_W};

#[path = "dawn_wallpaper.rs"]
mod dawn_wallpaper;

/// Windows the table can hold at once. The 16th `create_window` is refused.
pub const MAX_WINDOWS: usize = 16;

/// Height of a window's title bar, in pixels. This is the default; a
/// compositor can set another with
/// [`set_title_bar_height`](Compositor::set_title_bar_height).
pub const TITLE_BAR_H: i32 = 20;

/// Largest title-bar height [`set_title_bar_height`](Compositor::set_title_bar_height)
/// accepts. The 8x8 font is drawn at scale 2 inside it, so anything above this
/// is a bar with a lot of empty space.
#[cfg(test)]
pub const MAX_TITLE_BAR_H: i32 = 64;

/// Thickness of a window's border, in pixels, on all four sides.
pub const BORDER: i32 = 1;


/// Smallest legal frame width (one client pixel plus both borders).
pub const MIN_FRAME_W: i32 = 2 * BORDER + 1;

/// Longest title kept, in bytes. A longer title is truncated on a char
/// boundary; nothing is allocated for a title.
pub const TITLE_MAX: usize = 48;


/// Damage rectangles one [`compose`](Compositor::compose) can report. Past
/// this the compositor merges rectangles into the last one and counts the merge
/// in [`ComposeReport::dropped_rects`].
pub const MAX_DAMAGE_RECTS: usize = 32;

/// Largest screen the compositor will accept, in pixels. The back buffer is
/// `width * height` words, allocated once by [`Compositor::new_with`]; the
/// kernel heap is 8 MiB, so this is a hard ceiling and not a hint.
pub const MAX_SCREEN_W: usize = 1280;
/// Largest screen height the compositor will accept, in pixels.
pub const MAX_SCREEN_H: usize = 800;

/// Largest client surface one window may ask for, in pixels. Together with
/// `MAX_SCREEN_W * MAX_SCREEN_H` for the back buffer this keeps a session
/// inside the kernel's 8 MiB heap with room to spare.
pub const MAX_WINDOW_PIXELS: usize = 1024 * 768;

/// Cursor sprite width, in pixels.
pub const CURSOR_W: usize = 12;
/// Cursor sprite height, in pixels.
pub const CURSOR_H: usize = 19;
/// Sprite column that sits under the pointer position (the arrow tip).
pub const CURSOR_HOT_X: i32 = 0;
/// Sprite row that sits under the pointer position (the arrow tip).
pub const CURSOR_HOT_Y: i32 = 0;

/// How much of a dragged window must stay reachable on screen, in pixels.
pub const DRAG_MIN_VISIBLE: i32 = 24;

/// Left mouse button, as a bit in the `buttons` argument of
/// [`handle_pointer`](Compositor::handle_pointer).
pub const BUTTON_LEFT: u8 = 1 << 0;
/// Right mouse button. Reserved: the window manager consumes no right-click
/// action tonight, but it tracks the bit so a driver can pass the raw state.
#[cfg(test)]
pub const BUTTON_RIGHT: u8 = 1 << 1;
/// Middle mouse button. Reserved, as [`BUTTON_RIGHT`].
#[cfg(test)]
pub const BUTTON_MIDDLE: u8 = 1 << 2;

/// The arrow cursor: `0` transparent, `1` outline, `2` fill. Row 0 is the top.
pub const CURSOR_SPRITE: [[u8; CURSOR_W]; CURSOR_H] = [
    [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    [1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    [1, 2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    [1, 2, 2, 1, 0, 0, 0, 0, 0, 0, 0, 0],
    [1, 2, 2, 2, 1, 0, 0, 0, 0, 0, 0, 0],
    [1, 2, 2, 2, 2, 1, 0, 0, 0, 0, 0, 0],
    [1, 2, 2, 2, 2, 2, 1, 0, 0, 0, 0, 0],
    [1, 2, 2, 2, 2, 2, 2, 1, 0, 0, 0, 0],
    [1, 2, 2, 2, 2, 2, 2, 2, 1, 0, 0, 0],
    [1, 2, 2, 2, 2, 2, 2, 2, 2, 1, 0, 0],
    [1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 0],
    [1, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1],
    [1, 2, 2, 2, 1, 2, 2, 1, 0, 0, 0, 0],
    [1, 2, 2, 1, 0, 1, 2, 2, 1, 0, 0, 0],
    [1, 2, 1, 0, 0, 0, 1, 2, 2, 1, 0, 0],
    [1, 1, 0, 0, 0, 0, 0, 1, 2, 2, 1, 0],
    [1, 0, 0, 0, 0, 0, 0, 0, 1, 2, 2, 1],
    [0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 1],
    [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1],
];

/// Handle to a window. Ids are never reused within a boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WinId(pub u32);

impl WinId {
    /// The value a failed or absent lookup yields. Never returned by
    /// [`create_window`](Compositor::create_window).
    pub const INVALID: WinId = WinId(0);

    /// The raw id.
    #[cfg(test)]
    pub const fn raw(self) -> u32 {
        self.0
    }

    /// Whether this id could name a window (i.e. is not [`WinId::INVALID`]).
    pub const fn is_valid(self) -> bool {
        self.0 != 0
    }
}

/// An axis-aligned rectangle in screen pixels.
///
/// `x`/`y` are the top-left corner and may be negative; `w`/`h` are unsigned.
/// A zero width or height makes the rectangle empty: it contains nothing,
/// intersects nothing, and clips to nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    /// Left edge, in screen pixels.
    pub x: i32,
    /// Top edge, in screen pixels.
    pub y: i32,
    /// Width in pixels.
    pub w: u32,
    /// Height in pixels.
    pub h: u32,
}

impl Rect {
    /// A rectangle with its top-left corner at `(x, y)`.
    pub const fn new(x: i32, y: i32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }

    /// The x coordinate one pixel past the right edge.
    pub const fn right(&self) -> i32 {
        self.x.saturating_add(self.w as i32)
    }

    /// The y coordinate one pixel past the bottom edge.
    pub const fn bottom(&self) -> i32 {
        self.y.saturating_add(self.h as i32)
    }

    /// Whether the rectangle has no pixels.
    pub const fn is_empty(&self) -> bool {
        self.w == 0 || self.h == 0
    }

    /// Whether the pixel `(px, py)` is inside. Half-open on the right and
    /// bottom edges, so adjacent rectangles tile without overlap.
    pub const fn contains(&self, px: i32, py: i32) -> bool {
        !self.is_empty() && px >= self.x && py >= self.y && px < self.right() && py < self.bottom()
    }

    /// Whether every pixel of `inner` is inside `self`.
    pub const fn contains_rect(&self, inner: &Rect) -> bool {
        if inner.is_empty() {
            return true;
        }
        if self.is_empty() {
            return false;
        }
        inner.x >= self.x
            && inner.y >= self.y
            && inner.right() <= self.right()
            && inner.bottom() <= self.bottom()
    }

    /// The overlap of two rectangles, or `None` when they do not overlap.
    pub fn intersect(&self, other: &Rect) -> Option<Rect> {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = self.right().min(other.right());
        let y1 = self.bottom().min(other.bottom());
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        Some(Rect::new(x0, y0, (x1 - x0) as u32, (y1 - y0) as u32))
    }

    /// The smallest rectangle containing both. An empty operand is ignored;
    /// two empty operands give an empty rectangle.
    pub fn union(&self, other: &Rect) -> Rect {
        if self.is_empty() {
            return *other;
        }
        if other.is_empty() {
            return *self;
        }
        let x0 = self.x.min(other.x);
        let y0 = self.y.min(other.y);
        let x1 = self.right().max(other.right());
        let y1 = self.bottom().max(other.bottom());
        Rect::new(x0, y0, (x1 - x0) as u32, (y1 - y0) as u32)
    }

    /// The overlap of this rectangle with the screen, or `None` when it lies
    /// entirely off-screen. Every draw path uses this, so an off-screen window
    /// costs nothing and writes nothing.
    pub fn clip_to_screen(&self, screen: &ScreenInfo) -> Option<Rect> {
        let bounds = Rect::new(0, 0, screen.width as u32, screen.height as u32);
        self.intersect(&bounds)
    }
}

/// The title bar of a window frame: inside the border, at the top. This is the
/// default-height version; a compositor with a custom height uses
/// [`title_bar_of`].
pub const fn title_bar_rect(frame: Rect) -> Rect {
    title_bar_of(frame, TITLE_BAR_H)
}

/// [`title_bar_rect`] for a title bar `title_bar_h` pixels tall.
pub const fn title_bar_of(frame: Rect, title_bar_h: i32) -> Rect {
    let w = frame.w as i32 - 2 * BORDER;
    Rect::new(
        frame.x + BORDER,
        frame.y + BORDER,
        if w > 0 { w as u32 } else { 0 },
        if title_bar_h > 0 {
            title_bar_h as u32
        } else {
            0
        },
    )
}

/// The client (drawable) area of a window frame: everything below the title
/// bar, inside the border. Empty when the frame is too small, which
/// [`create_window`](Compositor::create_window) refuses up front. This is the
/// default-height version; a compositor with a custom height uses
/// [`client_of`].
pub const fn client_rect(frame: Rect) -> Rect {
    client_of(frame, TITLE_BAR_H)
}

/// [`client_rect`] for a title bar `title_bar_h` pixels tall.
pub const fn client_of(frame: Rect, title_bar_h: i32) -> Rect {
    let w = frame.w as i32 - 2 * BORDER;
    let h = frame.h as i32 - 2 * BORDER - title_bar_h;
    Rect::new(
        frame.x + BORDER,
        frame.y + BORDER + title_bar_h,
        if w > 0 { w as u32 } else { 0 },
        if h > 0 { h as u32 } else { 0 },
    )
}

/// A 24-bit colour, independent of the screen's pixel format.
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

    /// `self` moved toward `other` by `t` in `0..=256` (256 = `other`).
    const fn lerp(self, other: Rgb, t: u32) -> Rgb {
        Rgb {
            r: mix_channel(self.r, other.r, t),
            g: mix_channel(self.g, other.g, t),
            b: mix_channel(self.b, other.b, t),
        }
    }
}

/// One channel interpolated from `a` toward `b` by `t` in `0..=256`.
const fn mix_channel(a: u8, b: u8, t: u32) -> u8 {
    let a = a as i32;
    let b = b as i32;
    (a + (b - a) * t as i32 / 256) as u8
}

/// The pixel facts of the screen the compositor draws for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScreenInfo {
    /// Visible width in pixels, `1..=MAX_SCREEN_W`.
    pub width: usize,
    /// Visible height in pixels, `1..=MAX_SCREEN_H`.
    pub height: usize,
    /// Pixel layout of the device, and of every buffer the compositor owns.
    pub format: PixelFormat,
}

impl ScreenInfo {
    /// Screen facts from a GOP-style descriptor (`stride` is not needed: the
    /// back buffer is packed at `width`, and the glue blits with the device's
    /// own stride).
    pub const fn new(width: usize, height: usize, format: PixelFormat) -> Self {
        Self {
            width,
            height,
            format,
        }
    }

    /// `width * height`, the number of `u32` words the back buffer holds.
    pub const fn words(&self) -> usize {
        self.width * self.height
    }
}

/// What is painted behind every window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wallpaper {
    /// One flat colour.
    Solid(Rgb),
    /// A top-to-bottom linear gradient, interpolated per row.
    VerticalGradient {
        /// Colour of the top row.
        top: Rgb,
        /// Colour of the bottom row.
        bottom: Rgb,
    },
    /// Multi-layered warm dawn mountain-lake landscape with sun, ridges,
    /// mirror reflection, foreground pines, and perched geometric cat.
    DawnLandscape,
    /// A `cell`-pixel checkerboard of two colours.
    #[cfg(test)]
    Checker {
        /// First colour.
        a: Rgb,
        /// Second colour.
        b: Rgb,
        /// Square size in pixels; `0` is treated as `1`.
        cell: u32,
    },
}

/// Colours the window manager paints frames with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Theme {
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
    /// Cursor sprite outline.
    pub cursor_outline: Rgb,
    /// Cursor sprite fill.
    pub cursor_fill: Rgb,
}

impl Theme {
    /// The theme a fresh compositor starts with.
    pub const DEFAULT: Theme = Theme {
        title_bg: Rgb::rgb(58, 62, 74),
        title_bg_focused: Rgb::rgb(36, 110, 190),
        title_fg: Rgb::rgb(236, 238, 242),
        border: Rgb::rgb(90, 96, 110),
        border_focused: Rgb::rgb(120, 180, 250),
        client_bg: Rgb::rgb(16, 18, 22),
        cursor_outline: Rgb::BLACK,
        cursor_fill: Rgb::WHITE,
    };
}

/// Where the pointer is and what it is doing, as of the last
/// [`handle_pointer`](Compositor::handle_pointer) /
/// [`set_pointer`](Compositor::set_pointer).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PointerState {
    /// Cursor position in screen pixels, always inside the screen.
    pub x: i32,
    /// Cursor position in screen pixels, always inside the screen.
    pub y: i32,
    /// Button state as last reported, a mask of `BUTTON_*`.
    pub buttons: u8,
    /// Topmost window under the cursor, if any.
    pub hover: Option<WinId>,
    /// The window being dragged by its title bar, if a left-drag is active.
    pub drag: Option<WinId>,
}

impl PointerState {
    /// The state a fresh compositor starts with: cursor at the origin, no
    /// buttons, nothing hovered or dragged.
    pub const ORIGIN: PointerState = PointerState {
        x: 0,
        y: 0,
        buttons: 0,
        hover: None,
        drag: None,
    };
}

/// A screen-space rectangle to recomposite and then blit, already clipped to
/// the screen and never empty.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DamageRect {
    /// Left edge, `>= 0`.
    pub x: usize,
    /// Top edge, `>= 0`.
    pub y: usize,
    /// Width in pixels, `>= 1`.
    pub w: usize,
    /// Height in pixels, `>= 1`.
    pub h: usize,
}

/// What one [`compose`](Compositor::compose) did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ComposeReport {
    /// Rectangles recomposited, in the order the glue should blit them.
    pub rects: [DamageRect; MAX_DAMAGE_RECTS],
    /// How many entries of `rects` are meaningful, `0..=MAX_DAMAGE_RECTS`.
    pub rect_count: usize,
    /// Back-buffer pixels written by this pass.
    pub pixels: usize,
    /// Whether the whole screen was recomposited.
    pub full: bool,
    /// How many rectangles were merged away to fit `MAX_DAMAGE_RECTS`.
    pub dropped_rects: usize,
}

impl ComposeReport {
    /// An empty report: nothing was damaged, nothing was written.
    pub const EMPTY: ComposeReport = ComposeReport {
        rects: [DamageRect {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        }; MAX_DAMAGE_RECTS],
        rect_count: 0,
        pixels: 0,
        full: false,
        dropped_rects: 0,
    };

    /// The meaningful rectangles.
    pub fn rects(&self) -> &[DamageRect] {
        &self.rects[..self.rect_count.min(MAX_DAMAGE_RECTS)]
    }

    /// Whether this pass had nothing to do.
    pub const fn is_empty(&self) -> bool {
        self.rect_count == 0
    }
}

/// What kind of window a rectangle is.
///
/// The kind is fixed at creation and decides the frame decoration and whether
/// the window takes part in focus, drag and key routing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowKind {
    /// The ordinary window: `BORDER` on all sides, a `TITLE_BAR_H` title bar
    /// with the title text, focusable, draggable by its title bar, and the
    /// target of key routing when focused. `rect` is the outer frame.
    Frame,
    /// A bare rectangle with no border and no title bar: never focused, never
    /// dragged, never raised by a click, and never a key target. A click on it
    /// leaves focus unchanged. `rect` **is** the drawable area, so
    /// `window_client_rect` returns it unchanged. A session's top bar is a
    /// panel.
    Panel,
}

/// Why a window-manager call was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WmError {
    /// [`init_with_ownership`] has not run, or the screen had no usable framebuffer.
    NotInitialised,
    /// The compositor was already initialised with a different screen.
    AlreadyInitialised,
    /// `MAX_WINDOWS` windows already exist.
    TooManyWindows,
    /// The frame is too small for its borders and title bar, or its client
    /// area would be empty.
    InvalidRect,
    /// The screen is zero-sized or larger than `MAX_SCREEN_W` x `MAX_SCREEN_H`.
    ScreenTooLarge,
    /// The client surface would need more than `MAX_WINDOW_PIXELS` pixels.
    /// Refused before anything is allocated, so nothing is left half-built.
    OutOfMemory,
    /// A call tried to take the compositor borrow while one was already live.
    /// The kernel-facing [`handle_key`](crate::desktop::wm::handle_key) invokes
    /// handlers outside its borrow, so this should never happen; it exists so a
    /// future callback added inside a borrow is refused rather than aliasing
    /// the cell.
    Busy,
}

/// Key callback for a window. Registered with
/// [`set_key_handler`](Compositor::set_key_handler); called on the desktop
/// thread from [`handle_key`](crate::desktop::wm::handle_key) for the focused window.
/// A window with no handler gets [`poll_key`](Compositor::poll_key) instead.
///
/// A handler may call back into the `wm` free functions — that is the only way
/// it can draw or mark damage — so the kernel-facing
/// [`handle_key`](crate::desktop::wm::handle_key) decides the route inside the
/// compositor borrow and invokes the pointer only **after** that borrow has
/// ended. See [`KeyRoute`].
pub type KeyHandler = fn(WinId, &KeyEvent);

/// Where one key event goes, decided without calling anything.
///
/// This is the half of [`handle_key`](crate::desktop::wm::handle_key) that runs inside
/// the compositor borrow. Splitting it out is what makes a re-entrant handler
/// safe: the borrow is over before the callback is invoked, so a handler that
/// calls `wm::damage_window` or `wm::with_window_surface` takes a fresh,
/// unaliased borrow instead of a second `&mut` of the same cell.
#[derive(Clone, Copy, Debug)]
pub enum KeyRoute {
    /// The window manager consumed the event (`Alt+Tab`); the id is the window
    /// that now has focus.
    Consumed(WinId),
    /// The event was queued for this window; nothing is left to call.
    Queued(WinId),
    /// This window's handler must still be invoked with the event, outside any
    /// borrow.
    Handler(WinId, KeyHandler),
    /// Nothing is focused, or the focused window is gone.
    Nowhere,
}

/// A pixel buffer handed out by a [`PixelAllocator`]: where it starts and how
/// many `u32` words it holds.
///
/// The compositor never owns surface memory itself. The kernel backs a surface
/// with page-allocator frames (identity-mapped, so the physical address is the
/// pointer) and the host tests back one with heap memory, which is what keeps
/// this module pure and host-testable while the 8 MiB kernel heap stops paying
/// for the desktop.
#[derive(Clone, Copy)]
pub struct PixelBuf {
    ptr: *mut u32,
    words: usize,
}

impl PixelBuf {
    /// Wrap a pointer to `words` writable `u32` words.
    ///
    /// The caller is promising the pointer is valid for that many words and
    /// stays valid until the buffer is handed back to the allocator that made
    /// it; every use below is `unsafe` for that reason.
    pub const fn from_raw(ptr: *mut u32, words: usize) -> Self {
        Self { ptr, words }
    }

    /// How many words the buffer holds.
    pub const fn words(&self) -> usize {
        self.words
    }

    /// The buffer's address, which an allocator needs to give it back.
    ///
    /// Not `const`: a pointer-to-integer cast cannot happen during const eval.
    pub fn addr(&self) -> u64 {
        self.ptr as u64
    }

    /// The pixels, mutably.
    ///
    /// # Safety
    ///
    /// The buffer must still be allocated and no other reference to it may be
    /// live.
    pub unsafe fn as_mut_slice(&mut self) -> &mut [u32] {
        core::slice::from_raw_parts_mut(self.ptr, self.words)
    }

    /// The pixels.
    ///
    /// # Safety
    ///
    /// The buffer must still be allocated.
    pub unsafe fn as_slice(&self) -> &[u32] {
        core::slice::from_raw_parts(self.ptr, self.words)
    }
}

/// Where a surface's pixels come from.
///
/// Implementations hand out buffers whose contents are **undefined**: the
/// caller fills them, so a page-allocator surface costs no zeroing pass.
pub trait PixelAllocator {
    /// A buffer of `words` `u32` words, or `None` when this allocator cannot
    /// serve it.
    fn alloc(&self, words: usize) -> Option<PixelBuf>;

    /// Give a buffer back.
    ///
    /// # Safety
    ///
    /// `buf` must have come from this allocator and must not be in use.
    unsafe fn free(&self, buf: PixelBuf);
}

/// The default allocator: heap memory. The host tests use it, and it is what
/// [`Compositor::new`] reaches for when no allocator is named.
/// The UEFI kernel passes a page allocator to [`Compositor::new_with`] instead.
#[cfg(not(target_os = "uefi"))]
pub struct HeapPixels;

/// The heap allocator as a `'static` value, which is what the compositor holds.
#[cfg(not(target_os = "uefi"))]
pub static HEAP_PIXELS: HeapPixels = HeapPixels;

#[cfg(not(target_os = "uefi"))]
impl PixelAllocator for HeapPixels {
    fn alloc(&self, words: usize) -> Option<PixelBuf> {
        let mut pixels = alloc::vec![0u32; words];
        let ptr = pixels.as_mut_ptr();
        // The buffer now belongs to the `PixelBuf`; `free` rebuilds the vector
        // with the same length and capacity and drops it.
        core::mem::forget(pixels);
        Some(PixelBuf::from_raw(ptr, words))
    }

    unsafe fn free(&self, buf: PixelBuf) {
        drop(alloc::vec::Vec::from_raw_parts(
            buf.ptr, buf.words, buf.words,
        ));
    }
}

/// One window: its frame, its client pixels, its key queue.
struct Window {
    id: WinId,
    kind: WindowKind,
    title: String,
    frame: Rect,
    /// Title-bar height this window was created with, so its geometry cannot
    /// drift if the compositor's default changes later.
    title_bar_h: i32,
    /// `client_w * client_h` words, stride = client width, screen format.
    client: PixelBuf,
    client_w: usize,
    client_h: usize,
    keys: EventQueue,
    handler: Option<KeyHandler>,
    /// Set once a left-button press since creation landed anywhere other than
    /// this window.
    outside_pressed: bool,
}

impl Window {
    /// The title bar of this window's frame.
    fn title_bar(&self) -> Rect {
        title_bar_of(self.frame, self.title_bar_h)
    }

    /// The drawable area in screen pixels: the frame minus decoration for a
    /// [`WindowKind::Frame`], the whole frame for a [`WindowKind::Panel`].
    fn client_rect(&self) -> Rect {
        match self.kind {
            WindowKind::Frame => client_of(self.frame, self.title_bar_h),
            WindowKind::Panel => self.frame,
        }
    }
}

/// Pending damage: a fixed list plus a whole-screen flag. Never allocates.
struct DamageList {
    rects: [Rect; MAX_DAMAGE_RECTS],
    count: usize,
    full: bool,
    merged: usize,
}

impl DamageList {
    const fn new() -> Self {
        Self {
            rects: [Rect::new(0, 0, 0, 0); MAX_DAMAGE_RECTS],
            count: 0,
            full: false,
            merged: 0,
        }
    }

    fn clear(&mut self) {
        self.count = 0;
        self.full = false;
        self.merged = 0;
    }

    fn mark_all(&mut self) {
        self.full = true;
        self.count = 0;
    }

    fn push(&mut self, mut rect: Rect) {
        if self.full || rect.is_empty() {
            return;
        }
        // Evict older rects contained in `rect` and coalesce overlapping rects
        // whenever their union paints no more pixels than the two separately.
        // Re-scan after each merge because the grown union can subsume or
        // beneficially coalesce with earlier entries.
        let mut i = 0;
        while i < self.count {
            let existing = self.rects[i];
            if existing.contains_rect(&rect) {
                return;
            }
            let merged = if rect.contains_rect(&existing) {
                Some(rect)
            } else if existing.intersect(&rect).is_some() {
                let combined = existing.union(&rect);
                let combined_area = (combined.w as u64) * (combined.h as u64);
                let sum_area = ((existing.w as u64) * (existing.h as u64))
                    .saturating_add((rect.w as u64) * (rect.h as u64));
                (combined_area <= sum_area).then_some(combined)
            } else {
                None
            };
            if let Some(combined) = merged {
                rect = combined;
                self.count -= 1;
                for j in i..self.count {
                    self.rects[j] = self.rects[j + 1];
                }
                i = 0;
            } else {
                i += 1;
            }
        }
        if self.count == MAX_DAMAGE_RECTS {
            let last = self.rects[MAX_DAMAGE_RECTS - 1];
            self.rects[MAX_DAMAGE_RECTS - 1] = last.union(&rect);
            self.merged += 1;
            return;
        }
        self.rects[self.count] = rect;
        self.count += 1;
    }
}

/// A clipped drawing target over the back buffer.
///
/// Every method takes screen coordinates and clips to both `clip` and the
/// screen, so no caller can write outside the damage rectangle or the buffer.
struct Canvas<'a> {
    buf: &'a mut [u32],
    width: usize,
    height: usize,
}

impl<'a> Canvas<'a> {
    fn new(buf: &'a mut [u32], width: usize, height: usize) -> Self {
        Self { buf, width, height }
    }

    fn set(&mut self, x: i32, y: i32, clip: Rect, px: u32) {
        if x < clip.x || y < clip.y || x >= clip.right() || y >= clip.bottom() {
            return;
        }
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return;
        }
        let idx = y as usize * self.width + x as usize;
        if idx < self.buf.len() {
            self.buf[idx] = px;
        }
    }

    fn fill(&mut self, rect: Rect, clip: Rect, px: u32) {
        let Some(area) = rect.intersect(&clip) else {
            return;
        };
        let x0 = area.x.max(0);
        let y0 = area.y.max(0);
        let x1 = area.right().min(self.width as i32);
        let y1 = area.bottom().min(self.height as i32);
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        for y in y0..y1 {
            let row = y as usize * self.width;
            for x in x0..x1 {
                let idx = row + x as usize;
                if idx < self.buf.len() {
                    self.buf[idx] = px;
                }
            }
        }
    }

    /// Fill the horizontal span `[x0, x1)` on row `y`, clipped to `[cx0, cx1)`.
    #[inline]
    fn fill_span(&mut self, y: usize, x0: i32, x1: i32, cx0: i32, cx1: i32, px: u32) {
        let sx = x0.max(cx0).max(0);
        let ex = x1.min(cx1).min(self.width as i32);
        if sx >= ex || y >= self.height {
            return;
        }
        let row_start = y * self.width;
        let start = row_start + sx as usize;
        let end = row_start + ex as usize;
        if end <= self.buf.len() {
            self.buf[start..end].fill(px);
        }
    }

    /// Copy a `src_w` x `src_h` window surface, stride `src_stride`, to
    /// `(dst_x, dst_y)`. Source coordinates follow the destination, so a
    /// surface partly off-screen still lands its visible part correctly.
    fn blit(
        &mut self,
        src: &[u32],
        src_stride: usize,
        src_w: usize,
        src_h: usize,
        dst_x: i32,
        dst_y: i32,
        clip: Rect,
    ) {
        if src_stride == 0 || src.is_empty() {
            return;
        }
        let area = Rect::new(dst_x, dst_y, src_w as u32, src_h as u32);
        let Some(visible) = area.intersect(&clip) else {
            return;
        };
        let x0 = visible.x.max(0);
        let y0 = visible.y.max(0);
        let x1 = visible.right().min(self.width as i32);
        let y1 = visible.bottom().min(self.height as i32);
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        for y in y0..y1 {
            let src_row = (y - dst_y) as usize;
            if src_row >= src_h {
                break;
            }
            let row_base = src_row * src_stride;
            let dst_row = y as usize * self.width;
            for x in x0..x1 {
                let src_col = (x - dst_x) as usize;
                if src_col >= src_w {
                    break;
                }
                let s = row_base + src_col;
                let d = dst_row + x as usize;
                if s < src.len() && d < self.buf.len() {
                    self.buf[d] = src[s];
                }
            }
        }
    }

    /// Draw `text` with the 8x8 font at `scale`, clipped. One glyph is
    /// `GLYPH_W * scale` wide; glyph bit `gx` of a row is its column `gx`.
    fn text(&mut self, text: &str, x: i32, y: i32, scale: i32, clip: Rect, fg: u32) {
        if scale <= 0 {
            return;
        }
        let advance = (GLYPH_W as i32) * scale;
        for (i, ch) in text.chars().enumerate() {
            let gx0 = x + i as i32 * advance;
            if gx0 >= clip.right() {
                break;
            }
            if gx0.saturating_add(advance) <= clip.x {
                continue;
            }
            let glyph = glyph_or_fallback(ch);
            for (row, bits) in glyph.iter().enumerate() {
                if *bits == 0 {
                    continue;
                }
                for col in 0..GLYPH_W {
                    if bits & (1 << col) == 0 {
                        continue;
                    }
                    let px = gx0 + col as i32 * scale;
                    let py = y + row as i32 * scale;
                    self.fill(Rect::new(px, py, scale as u32, scale as u32), clip, fg);
                }
            }
        }
    }
}

/// The window manager as an owned value. See the module documentation for the
/// geometry, pixel-format and threading contracts.
pub struct Compositor {
    screen: ScreenInfo,
    // Registered by the desktop session, copied out before calling it.
    initial_refusal_reporter: Option<fn(InitialRefusal)>,
    /// Where this compositor's surfaces come from.
    alloc: &'static dyn PixelAllocator,
    back: PixelBuf,
    wallpaper: Wallpaper,
    theme: Theme,
    /// Title-bar height for windows created from now on. Defaults to
    /// [`TITLE_BAR_H`]; see [`Compositor::set_title_bar_height`].
    title_bar_h: i32,
    /// Cursor sprite, `0` transparent / `1` outline / `2` fill.
    cursor_sprite: [[u8; CURSOR_W]; CURSOR_H],
    /// Sprite pixel that sits under the pointer position.
    cursor_hot: (i32, i32),
    /// Bottom of the z-order first, top last.
    windows: Vec<Window>,
    next_id: u32,
    focus: Option<WinId>,
    // Slot per decoded identity, independent of keyboard focus and z-order.
    // 0 means untracked, MAX consumes the remainder of a cancelled chord.
    key_owner: [WinId; 256],
    tab_chord_held: bool,
    damage: DamageList,
    pointer: PointerState,
    cursor_visible: bool,
}

impl Compositor {
    /// Build a compositor for `screen`: allocates the back buffer and marks the
    /// whole screen damaged, so the first [`compose`](Compositor::compose)
    /// paints wallpaper, every window and the cursor.
    ///
    /// Refuses a zero-sized or oversized screen with
    /// [`WmError::ScreenTooLarge`].
    ///
    /// Host preview and host tests only. The UEFI kernel calls [`new_with`].
    #[cfg(not(target_os = "uefi"))]
    pub fn new(screen: ScreenInfo) -> Result<Self, WmError> {
        Self::new_with(screen, &HEAP_PIXELS)
    }

    /// Build a compositor for `screen`, taking every surface from `alloc`
    /// instead of the heap. The kernel passes a page-allocator implementation,
    /// which is what takes the back buffer and every client surface off the
    /// kernel heap.
    ///
    /// A refused back buffer is [`WmError::OutOfMemory`], and nothing is left
    /// allocated.
    pub fn new_with(
        screen: ScreenInfo,
        alloc: &'static dyn PixelAllocator,
    ) -> Result<Self, WmError> {
        if screen.width == 0
            || screen.height == 0
            || screen.width > MAX_SCREEN_W
            || screen.height > MAX_SCREEN_H
        {
            return Err(WmError::ScreenTooLarge);
        }
        let mut back = alloc.alloc(screen.words()).ok_or(WmError::OutOfMemory)?;
        // SAFETY: the allocator just handed this over and nothing else has it.
        unsafe { back.as_mut_slice() }.fill(0);
        let mut damage = DamageList::new();
        damage.mark_all();
        Ok(Self {
            screen,
            initial_refusal_reporter: None,
            alloc,
            back,
            wallpaper: Wallpaper::VerticalGradient {
                top: Rgb::rgb(22, 30, 48),
                bottom: Rgb::rgb(8, 10, 16),
            },
            theme: Theme::DEFAULT,
            title_bar_h: TITLE_BAR_H,
            cursor_sprite: CURSOR_SPRITE,
            cursor_hot: (CURSOR_HOT_X, CURSOR_HOT_Y),
            windows: Vec::new(),
            next_id: 1,
            focus: None,
            key_owner: [WinId::INVALID; 256],
            tab_chord_held: false,
            damage,
            pointer: PointerState::ORIGIN,
            cursor_visible: false,
        })
    }

    /// The screen this compositor was built for.
    pub fn screen(&self) -> ScreenInfo {
        self.screen
    }

    // ------------------------------------------------------------- windows

    fn index_of(&self, win: WinId) -> Option<usize> {
        self.windows.iter().position(|w| w.id == win)
    }

    /// Create a window and put it on top of the z-order, focused.
    ///
    /// `rect` is the outer frame (see the module documentation). `title` is
    /// truncated to `TITLE_MAX` bytes on a char boundary. The client surface
    /// starts cleared to [`Theme::client_bg`].
    ///
    /// The new window is the focused one, so a following
    /// [`handle_key`](crate::desktop::wm::handle_key) is routed to it.
    ///
    /// Equivalent to [`create_window_with`](Compositor::create_window_with)
    /// with [`WindowKind::Frame`].
    pub fn create_window(&mut self, title: &str, rect: Rect) -> Result<WinId, WmError> {
        self.create_window_with(title, rect, WindowKind::Frame)
    }

    /// [`create_window`](Compositor::create_window) with an explicit
    /// [`WindowKind`].
    ///
    /// A [`WindowKind::Frame`] is focused and raised on creation; a
    /// [`WindowKind::Panel`] is raised but never focused, and its `rect` is
    /// its whole drawable area (no border or title-bar inset).
    pub fn create_window_with(
        &mut self,
        title: &str,
        rect: Rect,
        kind: WindowKind,
    ) -> Result<WinId, WmError> {
        self.create_window_initialized(title, rect, kind, |_| Ok(()))
            .map(|(id, ())| id)
    }

    /// Prepare and paint a client before publishing its window or focus.
    /// The initializer runs under the compositor borrow and must not call the
    /// global window-manager functions. A refusal frees the unpublished surface
    /// directly; no window id, focus change or fallible destroy is involved.
    pub fn create_window_initialized<T>(
        &mut self,
        title: &str,
        rect: Rect,
        kind: WindowKind,
        initialize: impl FnOnce(&mut Surface<'_>) -> Result<T, WmError>,
    ) -> Result<(WinId, T), WmError> {
        if self.windows.len() >= MAX_WINDOWS || self.next_id == u32::MAX {
            return Err(WmError::TooManyWindows);
        }
        let title_bar_h = self.title_bar_h;
        let client = match kind {
            WindowKind::Frame => client_of(rect, title_bar_h),
            WindowKind::Panel => rect,
        };
        let (min_w, min_h) = match kind {
            WindowKind::Frame => (MIN_FRAME_W, title_bar_h + 2 * BORDER + 1),
            WindowKind::Panel => (1, 1),
        };
        if (rect.w as i32) < min_w || (rect.h as i32) < min_h || client.is_empty() {
            return Err(WmError::InvalidRect);
        }
        let pixels = (client.w as usize).saturating_mul(client.h as usize);
        if pixels > MAX_WINDOW_PIXELS {
            return Err(WmError::OutOfMemory);
        }

        // Complete all heap reservations before taking a client surface. A
        // later push cannot allocate, and title construction is fallible too.
        self.windows.try_reserve(1).map_err(|_| WmError::OutOfMemory)?;
        let prefix = title_prefix(title);
        let mut title = String::new();
        title.try_reserve_exact(prefix.len()).map_err(|_| WmError::OutOfMemory)?;
        title.push_str(prefix);
        let id = WinId(self.next_id);
        let bg = self.theme.client_bg.to_pixel(self.screen.format);
        let mut client_buf = self.alloc.alloc(pixels).ok_or(WmError::OutOfMemory)?;
        // SAFETY: the allocator just handed this over and nothing else has it.
        unsafe { client_buf.as_mut_slice() }.fill(bg);
        let initialized = match Surface::new(
            unsafe { client_buf.as_mut_slice() },
            client.w as usize,
            client.h as usize,
            client.w as usize,
            self.screen.format,
        ) {
            Ok(mut surface) => initialize(&mut surface),
            Err(_) => Err(WmError::InvalidRect),
        };
        let initialized = match initialized {
            Ok(value) => value,
            Err(error) => {
                // It never entered the window table; return its surface while
                // this same borrow still owns it. PixelBuf has no Drop.
                unsafe { self.alloc.free(client_buf) };
                return Err(error);
            }
        };
        let window = Window {
            id,
            kind,
            title,
            frame: rect,
            title_bar_h,
            client: client_buf,
            client_w: client.w as usize,
            client_h: client.h as usize,
            keys: EventQueue::new(),
            handler: None,
            outside_pressed: false,
        };
        self.windows.push(window);
        self.next_id = self.next_id.saturating_add(1);
        self.damage_rect(rect);
        if kind == WindowKind::Frame {
            let previous = self.focus.replace(id);
            if let Some(prev) = previous {
                if let Some(idx) = self.index_of(prev) {
                    self.damage_rect(self.windows[idx].frame);
                }
            }
        }
        Ok((id, initialized))
    }

    /// The kind `win` was created with.
    pub fn window_kind(&self, win: WinId) -> Option<WindowKind> {
        self.index_of(win).map(|i| self.windows[i].kind)
    }

    /// Remove a window and its surface. The next window down the z-order
    /// becomes focused; with no windows left, focus is `None`. Returns whether
    /// the id named a live window.
    pub fn destroy_window(&mut self, win: WinId) -> bool {
        let Some(idx) = self.index_of(win) else {
            return false;
        };
        let frame = self.windows[idx].frame;
        let window = self.windows.remove(idx);
        // SAFETY: the surface came from this compositor's allocator, nothing
        // else references it now that the window is out of the table.
        unsafe { self.alloc.free(window.client) };
        self.damage_rect(frame);
        if self.focus == Some(win) {
            self.focus = self
                .windows
                .iter()
                .rev()
                .find(|w| w.kind == WindowKind::Frame)
                .map(|w| w.id);
            if let Some(new) = self.focus {
                if let Some(i) = self.index_of(new) {
                    self.damage_rect(self.windows[i].frame);
                }
            }
        }
        if self.pointer.drag == Some(win) {
            self.pointer.drag = None;
        }
        self.pointer.hover = self.window_at(self.pointer.x, self.pointer.y);
        true
    }

    /// Return every surface this compositor owns to `alloc` and drop the rest
    /// (the disposal half of [`wm::dispose_owned`]).
    ///
    /// Takes `self` by value and drains the window table before freeing the
    /// back buffer, so each client surface and the back buffer move exactly
    /// once: the compositor is already out of the global, no `destroy_window`
    /// can reach these windows, and the emptied table drops nothing that owns
    /// a surface (`PixelBuf` is `Copy`; the allocator is the owner). There is
    /// no framebuffer work here — a partial blit has already changed pixels
    /// the software side cannot take back.
    pub(super) fn dispose(mut self) {
        for window in self.windows.drain(..) {
            // SAFETY: the surface came from this compositor's allocator, the
            // window is out of the table, and the compositor is out of the
            // global, so nothing else references it.
            unsafe { self.alloc.free(window.client) };
        }
        // SAFETY: same argument for the back buffer; `self` is consumed, so
        // this is the only free of it.
        unsafe { self.alloc.free(self.back) };
    }

    /// How many windows exist.
    #[cfg(test)]
    pub fn window_count(&self) -> usize {
        self.windows.len()
    }

    /// Window ids from the bottom of the z-order to the top. Allocates; for
    /// tests and the smoke harness, not for a redraw path.
    #[cfg(test)]
    pub fn z_order(&self) -> Vec<WinId> {
        self.windows.iter().map(|w| w.id).collect()
    }

    /// The outer frame of `win`, in screen pixels.
    pub fn window_rect(&self, win: WinId) -> Option<Rect> {
        self.index_of(win).map(|i| self.windows[i].frame)
    }

    /// The client area of `win`, in screen pixels — where
    /// [`with_window_surface`](Compositor::with_window_surface) draws.
    pub fn window_client_rect(&self, win: WinId) -> Option<Rect> {
        self.index_of(win).map(|i| self.windows[i].client_rect())
    }

    /// Called by the desktop immediately after a complete transfer. Damage
    /// alone says nothing about which window supplied the final pixels.
    #[cfg(test)]
    pub fn client_region_visible(&self, win: WinId, local: Rect) -> bool {
        let Some(i) = self.index_of(win) else { return false };
        let client = self.windows[i].client_rect();
        if local.is_empty() || local.x < 0 || local.y < 0
            || (local.x as u32).saturating_add(local.w) > client.w
            || (local.y as u32).saturating_add(local.h) > client.h
        {
            return false;
        }
        let (Some(x), Some(y)) = (client.x.checked_add(local.x), client.y.checked_add(local.y))
        else { return false };
        let area = Rect::new(x, y, local.w, local.h);
        if area.clip_to_screen(&self.screen) != Some(area)
            || self.windows[i + 1..].iter().any(|w| w.frame.intersect(&area).is_some())
        {
            return false;
        }
        if self.cursor_visible {
            let sprite = Self::cursor_rect(self.pointer.x, self.pointer.y, self.cursor_hot);
            if let Some(overlap) = sprite.intersect(&area) {
                for cy in overlap.y..overlap.bottom() {
                    for cx in overlap.x..overlap.right() {
                        if self.cursor_sprite[(cy - sprite.y) as usize][(cx - sprite.x) as usize] != 0 {
                            return false;
                        }
                    }
                }
            }
        }
        true
    }

    /// The title of `win`.
    #[cfg(test)]
    pub fn window_title(&self, win: WinId) -> Option<&str> {
        self.index_of(win).map(|i| self.windows[i].title.as_str())
    }

    /// Replace a title. Returns whether the id named a live window.
    #[cfg(test)]
    pub fn set_title(&mut self, win: WinId, title: &str) -> bool {
        let Some(idx) = self.index_of(win) else {
            return false;
        };
        self.windows[idx].title = truncate_title(title);
        self.damage_rect(self.windows[idx].frame);
        true
    }


    /// Bring `win` to the top of the z-order. Focus is unchanged.
    pub fn raise(&mut self, win: WinId) -> bool {
        let Some(idx) = self.index_of(win) else {
            return false;
        };
        if idx + 1 == self.windows.len() {
            return true;
        }
        let window = self.windows.remove(idx);
        self.damage_rect(window.frame);
        self.windows.push(window);
        true
    }

    /// Give `win` the keyboard focus and bring it to the top. Keys go to the
    /// focused window until focus changes. A [`WindowKind::Panel`] is not
    /// focusable, so this returns `false` for one.
    pub fn focus(&mut self, win: WinId) -> bool {
        let Some(idx) = self.index_of(win) else {
            return false;
        };
        if self.windows[idx].kind != WindowKind::Frame {
            return false;
        }
        if self.focus != Some(win) {
            if let Some(prev) = self.focus {
                if let Some(i) = self.index_of(prev) {
                    self.damage_rect(self.windows[i].frame);
                }
            }
            self.focus = Some(win);
            self.damage_rect(self.windows[idx].frame);
        }
        self.raise(win)
    }

    /// The focused window, or `None` when nothing has focus.
    pub fn focused(&self) -> Option<WinId> {
        self.focus
    }

    /// The topmost window whose rect contains the pixel `(x, y)`, of either
    /// kind. The caller decides what a hit means: a press on a
    /// [`WindowKind::Panel`] changes nothing.
    pub fn window_at(&self, x: i32, y: i32) -> Option<WinId> {
        self.windows
            .iter()
            .rev()
            .find(|w| w.frame.contains(x, y))
            .map(|w| w.id)
    }

    /// Whether a transient overlay panel `win` still sits at the top of the
    /// z-order with no left-button press outside it since it opened.
    pub fn popup_active(&self, win: WinId) -> bool {
        match self.windows.last() {
            Some(top) => top.id == win && !top.outside_pressed,
            None => false,
        }
    }

    // ------------------------------------------------------------- drawing

    /// Draw into a window's client surface.
    ///
    /// The surface is `client_rect` sized, stride equal to its width, in the
    /// screen's pixel format, so a `aios_text_render::TextTerminal` can
    /// `render_into` it directly. For a [`WindowKind::Panel`] the surface is
    /// the whole `rect`. Drawing does **not** mark damage: call
    /// [`damage_window`](Compositor::damage_window) or
    /// [`damage_window_rect`](Compositor::damage_window_rect) afterwards, or
    /// let the caller's next `compose` follow a `damage_all`.
    ///
    /// Returns `None` when the id does not name a live window.
    pub fn with_window_surface<R>(
        &mut self,
        win: WinId,
        f: impl FnOnce(&mut Surface<'_>) -> R,
    ) -> Option<R> {
        let idx = self.index_of(win)?;
        let format = self.screen.format;
        let window = &mut self.windows[idx];
        // SAFETY: the surface is live for as long as the window is in the
        // table, and this borrow is the only one.
        let mut surface = Surface::new(
            unsafe { window.client.as_mut_slice() },
            window.client_w,
            window.client_h,
            window.client_w,
            format,
        )
        .ok()?;
        Some(f(&mut surface))
    }

    /// Mark a window's whole frame damaged.
    pub fn damage_window(&mut self, win: WinId) -> bool {
        match self.index_of(win) {
            Some(idx) => {
                self.damage_rect(self.windows[idx].frame);
                true
            }
            None => false,
        }
    }

    /// Mark a rectangle of a window's **client** area damaged, given in client
    /// coordinates (`(0, 0)` is the client's top-left). Out-of-range
    /// coordinates are clipped; an empty result marks nothing.
    pub fn damage_window_rect(&mut self, win: WinId, rect: Rect) -> bool {
        let Some(idx) = self.index_of(win) else {
            return false;
        };
        let client = self.windows[idx].client_rect();
        let local = Rect::new(client.x + rect.x, client.y + rect.y, rect.w, rect.h);
        if let Some(clipped) = local.intersect(&client) {
            self.damage_rect(clipped);
        }
        true
    }

    /// Mark a screen-space rectangle damaged.
    pub fn damage_rect(&mut self, rect: Rect) {
        self.damage.push(rect);
    }

    /// Mark the whole screen damaged. The next compose is a full repaint.
    pub fn damage_all(&mut self) {
        self.damage.mark_all();
    }

    /// Recomposite every damaged rectangle into the back buffer and clear the
    /// damage list.
    ///
    /// Painting order inside each rectangle: wallpaper, then windows bottom to
    /// top (border, title bar and title text, then the window's client
    /// surface), then the cursor sprite when it intersects. Allocates nothing
    /// and logs nothing, so the glue may call it outside the framebuffer lock
    /// and blit the reported rectangles inside it.
    pub fn compose(&mut self) -> ComposeReport {
        let mut report = ComposeReport::EMPTY;
        let screen = self.screen;
        let whole = Rect::new(0, 0, screen.width as u32, screen.height as u32);

        if self.damage.full {
            self.paint(whole);
            report.rects[0] = DamageRect {
                x: 0,
                y: 0,
                w: screen.width,
                h: screen.height,
            };
            report.rect_count = 1;
            report.pixels = screen.words();
            report.full = true;
            report.dropped_rects = self.damage.merged;
            self.damage.clear();
            return report;
        }

        let pending = self.damage.rects;
        let mut pixels = 0usize;
        for i in 0..self.damage.count {
            let Some(area) = pending[i].clip_to_screen(&screen) else {
                continue;
            };
            if report.rect_count == MAX_DAMAGE_RECTS {
                report.dropped_rects += 1;
                continue;
            }
            self.paint(area);
            report.rects[report.rect_count] = DamageRect {
                x: area.x as usize,
                y: area.y as usize,
                w: area.w as usize,
                h: area.h as usize,
            };
            report.rect_count += 1;
            pixels += (area.w as usize) * (area.h as usize);
        }
        report.pixels = pixels;
        report.dropped_rects += self.damage.merged;
        self.damage.clear();
        report
    }

    /// Compose and retain damage for retry unless every reported pixel transfers.
    pub fn compose_and_present(
        &mut self,
        present: impl FnOnce(&ComposeReport, &[u32], ScreenInfo) -> usize,
    ) -> usize {
        let report = self.compose();
        if report.is_empty() {
            return 0;
        }
        let transferred = present(&report, self.back_buffer(), self.screen);
        if transferred != report.pixels {
            self.damage.mark_all();
            return 0;
        }
        transferred
    }

    // Every client blit is opaque, including BGRA. Start at the highest
    // client that covers the *whole* damage rectangle. Chrome alone never
    // qualifies. Upper windows and the cursor still paint in the usual order.
    fn covered_base(&self, clip: Rect) -> Option<usize> {
        if clip.is_empty() || clip.x < 0 || clip.y < 0
            || clip.w as usize > self.screen.width.saturating_sub(clip.x as usize)
            || clip.h as usize > self.screen.height.saturating_sub(clip.y as usize)
        {
            return None;
        }
        self.windows.iter().rposition(|window| {
            let c = window.client_rect();
            c.contains_rect(&clip)
                && i64::from(clip.x) + i64::from(clip.w) <= i64::from(c.x) + i64::from(c.w)
                && i64::from(clip.y) + i64::from(clip.h) <= i64::from(c.y) + i64::from(c.h)
                && window.client_w == c.w as usize
                && window.client_h == c.h as usize
                && window.client_w.checked_mul(window.client_h)
                    .is_some_and(|n| n <= window.client.words())
        })
    }

    fn paint(&mut self, clip: Rect) {
        let base = self.covered_base(clip);
        self.paint_layers(clip, base);
    }

    fn paint_layers(&mut self, clip: Rect, base: Option<usize>) {
        let screen = self.screen;
        let format = screen.format;
        let theme = self.theme;
        let focus = self.focus;
        let wallpaper = self.wallpaper;
        // SAFETY: the back buffer is live for the compositor's lifetime.
        let mut canvas = Canvas::new(
            unsafe { self.back.as_mut_slice() },
            screen.width,
            screen.height,
        );

        match wallpaper {
            _ if base.is_some() => {}
            Wallpaper::Solid(color) => {
                canvas.fill(clip, clip, color.to_pixel(format));
            }
            Wallpaper::VerticalGradient { top, bottom } => {
                let span = (screen.height.saturating_sub(1)).max(1) as i32;
                for y in clip.y.max(0)..clip.bottom().min(screen.height as i32) {
                    let t = ((y * 256) / span).clamp(0, 256) as u32;
                    let px = top.lerp(bottom, t).to_pixel(format);
                    canvas.fill(Rect::new(clip.x, y, clip.w, 1), clip, px);
                }
            }
            Wallpaper::DawnLandscape => {
                dawn_wallpaper::paint(&mut canvas, screen.width, screen.height, format, clip);
            }
            #[cfg(test)]
            Wallpaper::Checker { a, b, cell } => {
                let cell = cell.max(1) as i32;
                let (pa, pb) = (a.to_pixel(format), b.to_pixel(format));
                for y in clip.y.max(0)..clip.bottom().min(screen.height as i32) {
                    for x in clip.x.max(0)..clip.right().min(screen.width as i32) {
                        let odd = (x / cell + y / cell) & 1 == 1;
                        canvas.set(x, y, clip, if odd { pb } else { pa });
                    }
                }
            }
        }

        for (index, window) in self.windows.iter().enumerate().skip(base.unwrap_or(0)) {
            if window.frame.intersect(&clip).is_none() {
                continue;
            }
            let covered = base == Some(index);
            if !covered && matches!(window.kind, WindowKind::Frame) {
                let focused = focus == Some(window.id);
                let border = if focused {
                    theme.border_focused
                } else {
                    theme.border
                };
                let title_bg = if focused {
                    theme.title_bg_focused
                } else {
                    theme.title_bg
                };
                canvas.fill(window.frame, clip, border.to_pixel(format));
                let bar = window.title_bar();
                canvas.fill(bar, clip, title_bg.to_pixel(format));
                // Subtle bottom rule separating title chrome from client area;
                // starts past the left inset so `(bar.x, bar.bottom() - 1)` stays `title_bg`.
                if matches!(wallpaper, Wallpaper::DawnLandscape) && bar.w >= 12 && bar.h >= 6 {
                    let rule = if focused {
                        theme.border_focused
                    } else {
                        title_bg.lerp(theme.border, 96)
                    };
                    canvas.fill(
                        Rect::new(bar.x + 4, bar.bottom().saturating_sub(1), bar.w - 8, 1),
                        clip,
                        rule.to_pixel(format),
                    );
                }
                // 8x8 glyphs at scale 2 are 16 px tall inside a 20 px bar.
                let scale = if window.title_bar_h >= 2 * GLYPH_H as i32 + 4 {
                    2
                } else {
                    1
                };
                let text_x = bar.x + 4;
                let text_y = bar.y + (window.title_bar_h - (GLYPH_H as i32) * scale) / 2;
                let title_clip =
                    Rect::new(bar.x, bar.y, bar.w.saturating_sub(4), bar.h).intersect(&clip);
                if let Some(title_clip) = title_clip {
                    canvas.text(
                        window.title.as_str(),
                        text_x,
                        text_y,
                        scale,
                        title_clip,
                        theme.title_fg.to_pixel(format),
                    );
                }
                // Non-interactive focus indicator on the right of the title bar
                // (terracotta active bar vs quiet slate pip) when clear of title text.
                let title_end_x = text_x.saturating_add(
                    (window.title.chars().count() as i32).saturating_mul((GLYPH_W as i32) * scale),
                );
                if matches!(wallpaper, Wallpaper::DawnLandscape)
                    && bar.h >= 12
                    && bar.right().saturating_sub(18) > title_end_x.saturating_add(8)
                {
                    let pip_h = 4;
                    let pip_y = bar.y.saturating_add((bar.h as i32 - pip_h) / 2);
                    if focused {
                        let accent = theme.border_focused.to_pixel(format);
                        canvas.fill(
                            Rect::new(bar.right().saturating_sub(18), pip_y, 12, pip_h as u32),
                            clip,
                            accent,
                        );
                    } else {
                        let muted = title_bg.lerp(theme.border, 140).to_pixel(format);
                        canvas.fill(
                            Rect::new(bar.right().saturating_sub(12), pip_y, 6, pip_h as u32),
                            clip,
                            muted,
                        );
                    }
                }
            }
            let client = window.client_rect();
            // SAFETY: the surface is live while the window is.
            let src = unsafe { window.client.as_slice() };
            if covered {
                // Both bounds were proved by covered_base. The client is
                // packed, while the screen has its own independent width.
                let x = (i64::from(clip.x) - i64::from(client.x)) as usize;
                let y = (i64::from(clip.y) - i64::from(client.y)) as usize;
                let width = clip.w as usize;
                for dy in 0..clip.h as usize {
                    let from = (y + dy) * window.client_w + x;
                    let to = (clip.y as usize + dy) * canvas.width + clip.x as usize;
                    canvas.buf[to..to + width].copy_from_slice(&src[from..from + width]);
                }
            } else {
                canvas.blit(
                    src,
                    window.client_w,
                    window.client_w,
                    window.client_h,
                    client.x,
                    client.y,
                    clip,
                );
            }
        }

        if self.cursor_visible {
            let outline = theme.cursor_outline.to_pixel(format);
            let fill = theme.cursor_fill.to_pixel(format);
            let ox = self.pointer.x - self.cursor_hot.0;
            let oy = self.pointer.y - self.cursor_hot.1;
            for (row, cols) in self.cursor_sprite.iter().enumerate() {
                for (col, kind) in cols.iter().enumerate() {
                    let px = match kind {
                        0 => continue,
                        1 => outline,
                        _ => fill,
                    };
                    canvas.set(ox + col as i32, oy + row as i32, clip, px);
                }
            }
        }
    }

    /// The back buffer: `screen.width * screen.height` words, stride equal to
    /// `screen.width`, in the screen's pixel format. This is the read side of
    /// the blit boundary — the glue copies it to device memory.
    pub fn back_buffer(&self) -> &[u32] {
        // SAFETY: the back buffer is live for the compositor's lifetime.
        unsafe { self.back.as_slice() }
    }

    /// One back-buffer pixel, or `None` outside the screen. For tests and the
    /// smoke harness.
    pub fn back_buffer_pixel(&self, x: usize, y: usize) -> Option<u32> {
        if x >= self.screen.width || y >= self.screen.height {
            return None;
        }
        // SAFETY: the back buffer is live for the compositor's lifetime.
        unsafe { self.back.as_slice() }
            .get(y * self.screen.width + x)
            .copied()
    }

    // ------------------------------------------------------------- pointer

    /// The screen rectangle the cursor sprite covers at `(x, y)`.
    fn cursor_rect(x: i32, y: i32, hot: (i32, i32)) -> Rect {
        Rect::new(x - hot.0, y - hot.1, CURSOR_W as u32, CURSOR_H as u32)
    }

    /// Clamp a pointer position into the screen.
    fn clamp_pointer(&self, x: i32, y: i32) -> (i32, i32) {
        (
            x.clamp(0, self.screen.width as i32 - 1),
            y.clamp(0, self.screen.height as i32 - 1),
        )
    }

    /// Feed one relative pointer report: motion `(dx, dy)` in pixels plus the
    /// **current** button state (not an edge — the compositor derives edges).
    ///
    /// * The cursor moves by `(dx, dy)` and is clamped to the screen.
    /// * A left-button press over a [`WindowKind::Frame`] raises and focuses
    ///   it; over its title bar it also starts a drag.
    /// * While a drag is active the window moves by `(dx, dy)`, clamped so at
    ///   least `DRAG_MIN_VISIBLE` pixels of it stay on screen.
    /// * A left-button release ends the drag.
    /// * A press on empty desktop or on a [`WindowKind::Panel`] leaves focus
    ///   unchanged; right and middle buttons are tracked and otherwise ignored.
    pub fn handle_pointer(&mut self, dx: i32, dy: i32, buttons: u8) -> PointerState {
        let before = self.pointer;
        let (x, y) = self.clamp_pointer(before.x.saturating_add(dx), before.y.saturating_add(dy));
        let left_now = buttons & BUTTON_LEFT != 0;
        let left_was = before.buttons & BUTTON_LEFT != 0;

        self.pointer.x = x;
        self.pointer.y = y;
        self.pointer.buttons = buttons;
        let hot = self.cursor_hot;
        if self.cursor_visible {
            self.damage_rect(Self::cursor_rect(before.x, before.y, hot));
            self.damage_rect(Self::cursor_rect(x, y, hot));
        }

        match before.drag {
            Some(id) if left_now => {
                // Drag: the grab point stays under the cursor, so move by the
                // cursor's real (clamped) delta and keep the window reachable.
                let moved_x = x - before.x;
                let moved_y = y - before.y;
                if (moved_x != 0 || moved_y != 0) && self.index_of(id).is_some() {
                    let idx = self.index_of(id).expect("checked above");
                    let old = self.windows[idx].frame;
                    let min_x = -(old.w as i32 - DRAG_MIN_VISIBLE).max(0);
                    let max_x = self.screen.width as i32 - DRAG_MIN_VISIBLE;
                    let min_y = 0;
                    let max_y = (self.screen.height as i32 - self.title_bar_h).max(0);
                    let new = Rect::new(
                            old.x.saturating_add(moved_x).clamp(min_x, max_x.max(min_x)),
                            old.y.saturating_add(moved_y).clamp(min_y, max_y.max(min_y)),
                        old.w,
                        old.h,
                    );
                    if new != old {
                        self.windows[idx].frame = new;
                        self.damage_rect(old);
                        self.damage_rect(new);
                    }
                }
            }
            Some(_) => {
                // Release ends the drag; nothing else changes.
                self.pointer.drag = None;
            }
            None => {
                if left_now && !left_was {
                    let hit = self.window_at(x, y);
                    for window in &mut self.windows {
                        if Some(window.id) != hit {
                            window.outside_pressed = true;
                        }
                    }
                    if let Some(id) = hit {
                        if self.window_kind(id) == Some(WindowKind::Frame) {
                            self.focus(id);
                            if let Some(idx) = self.index_of(id) {
                                let bar = self.windows[idx].title_bar();
                                if bar.contains(x, y) {
                                    self.pointer.drag = Some(id);
                                }
                            }
                        }
                    }
                }
            }
        }

        self.pointer.hover = self.window_at(x, y);
        self.pointer
    }

    /// Warp the cursor to an absolute position, clamped to the screen, and
    /// re-evaluate hover. No button edges are derived.
    pub fn set_pointer(&mut self, x: i32, y: i32) -> PointerState {
        let before = self.pointer;
        let (x, y) = self.clamp_pointer(x, y);
        self.pointer.x = x;
        self.pointer.y = y;
        let hot = self.cursor_hot;
        if self.cursor_visible {
            self.damage_rect(Self::cursor_rect(before.x, before.y, hot));
            self.damage_rect(Self::cursor_rect(x, y, hot));
        }
        self.pointer.hover = self.window_at(x, y);
        self.pointer
    }

    /// The pointer state as of the last report.
    pub fn pointer_state(&self) -> PointerState {
        self.pointer
    }

    /// Show or hide the cursor sprite. Hidden is the default until the first
    /// pointer report arrives, so a headless boot paints no stray arrow.
    pub fn set_cursor_visible(&mut self, visible: bool) {
        if self.cursor_visible == visible {
            return;
        }
        self.cursor_visible = visible;
        self.damage_rect(Self::cursor_rect(
            self.pointer.x,
            self.pointer.y,
            self.cursor_hot,
        ));
    }

    /// Whether the cursor sprite is painted.
    #[cfg(test)]
    pub fn cursor_visible(&self) -> bool {
        self.cursor_visible
    }

    // ------------------------------------------------------------- keyboard

    /// Register a key callback for `win`. With a handler, keys for the focused
    /// window are delivered to it and nothing is queued; without one they go to
    /// the window's bounded key queue.
    #[cfg(test)]
    pub fn set_key_handler(&mut self, win: WinId, handler: KeyHandler) -> bool {
        match self.index_of(win) {
            Some(idx) => {
                self.windows[idx].handler = Some(handler);
                true
            }
            None => false,
        }
    }

    /// Route one key event to the focused window and return where it went, or
    /// `None` when nothing is focused.
    ///
    /// `Alt+Tab` is reserved by the window manager: it cycles focus to the next
    /// [`WindowKind::Frame`] in the z-order and is **not** delivered, and the
    /// return value is the window that now has focus. Every other event reaches
    /// the focused window unchanged — through its [`KeyHandler`] when it has
    /// one, otherwise into its queue.
    ///
    /// On an owned [`Compositor`] the handler runs after [`route_key`] has
    /// returned, still inside this method's `&mut self`; a handler has no
    /// reference to the compositor, so it can only reach the *global* one, and
    /// the global wrapper never routes through this method. Host tests call
    /// this on an owned compositor; the kernel free function does not.
    #[cfg(test)]
    pub fn handle_key(&mut self, ev: &KeyEvent) -> Option<WinId> {
        match self.route_key(ev) {
            KeyRoute::Handler(id, handler) => {
                handler(id, ev);
                Some(id)
            }
            KeyRoute::Consumed(id) | KeyRoute::Queued(id) => Some(id),
            KeyRoute::Nowhere => None,
        }
    }

    /// Select the next frame for a focus snapshot without allocating or changing
    /// z-order. Skip panels, wrap after the last frame, and choose the last
    /// frame when the snapshot does not name a frame in this table.
    pub(super) fn focus_successor(&self, focused: Option<WinId>) -> Option<WinId> {
        let mut frames = self.windows.iter().filter(|w| w.kind == WindowKind::Frame);
        let first = frames.next()?.id;
        let mut previous = first;
        for frame in frames {
            if Some(previous) == focused {
                return Some(frame.id);
            }
            previous = frame.id;
        }
        Some(if Some(previous) == focused {
            first
        } else {
            previous
        })
    }
    /// End capture without changing keyboard focus, click targets or geometry.
    /// A decoder restart must not emit a stale release into a new owner.
    pub fn cancel_input(&mut self) {
        self.key_owner.fill(WinId(u32::MAX));
        self.tab_chord_held = false;
        self.pointer.buttons = 0;
        self.pointer.drag = None;
    }


    /// The routing half of [`handle_key`](crate::desktop::wm::handle_key): it decides
    /// where the event goes and performs everything that needs the borrow
    /// (focus cycling, queueing), and returns the [`KeyRoute`] so the caller
    /// can invoke a [`KeyHandler`] after the borrow has ended.
    pub fn route_key(&mut self, ev: &KeyEvent) -> KeyRoute {
        use aios_ps2kbd::Action;
        const SUPPRESSED: WinId = WinId(u32::MAX);
        let key = ev.key as usize;
        if is_focus_chord(ev) {
            // A repeat of an ordinary Tab cannot start a chord after a
            // different key goes down, or steal the original key-up.
            if ev.action == Action::Repeat && !self.tab_chord_held {
                return KeyRoute::Nowhere;
            }
            self.tab_chord_held = true;
            self.key_owner[key] = SUPPRESSED;
            let Some(next) = self.focus_successor(self.focus) else {
                return KeyRoute::Nowhere;
            };
            self.focus(next);
            return KeyRoute::Consumed(next);
        }

        if ev.key == Key::Tab && ev.action != Action::Repeat {
            self.tab_chord_held = false;
        }
        let id = match ev.action {
            Action::Press => {
                let owner = self.focus.unwrap_or(SUPPRESSED);
                self.key_owner[key] = owner;
                owner
            }
            Action::Repeat => {
                let owner = self.key_owner[key];
                if self.focus != Some(owner) {
                    return KeyRoute::Nowhere;
                }
                owner
            }
            Action::Release => {
                let owner = core::mem::replace(&mut self.key_owner[key], WinId::INVALID);
                // Compatibility for callers forwarding a standalone break.
                // The production decoder already rejects spurious breaks.
                if owner == WinId::INVALID {
                    self.focus.unwrap_or(SUPPRESSED)
                } else {
                    owner
                }
            }
        };
        let Some(idx) = self.index_of(id) else {
            return KeyRoute::Nowhere;
        };
        match self.windows[idx].handler {
            Some(handler) => KeyRoute::Handler(id, handler),
            None => {
                self.windows[idx].keys.push(*ev);
                KeyRoute::Queued(id)
            }
        }
    }

    /// The oldest queued key event for `win`. Only windows without a
    /// [`KeyHandler`] accumulate a queue.
    pub fn poll_key(&mut self, win: WinId) -> Option<KeyEvent> {
        let idx = self.index_of(win)?;
        self.windows[idx].keys.pop()
    }

    /// [`poll_key`](Compositor::poll_key) translated to the console byte the
    /// shell's line editor consumes (`aios_ps2kbd::shell_byte`); `None` when
    /// the queue is empty.
    ///
    /// Keeps taking events until one yields a byte. A key release and a
    /// modifier produce none, and stopping on one would report an idle
    /// keyboard while a real key is still queued behind it — the shell's
    /// `read_line` would then take a COM1 byte ahead of that key. The loop ends
    /// because [`poll_key`](Compositor::poll_key) answers `None` only for an
    /// empty queue.
    pub fn poll_key_byte(&mut self, win: WinId) -> Option<u8> {
        loop {
            let event = self.poll_key(win)?;
            if let Some(byte) = aios_ps2kbd::shell_byte(event) {
                return Some(byte);
            }
        }
    }

    /// How many key events are queued for `win`.
    #[cfg(test)]
    pub fn pending_keys(&self, win: WinId) -> usize {
        self.index_of(win)
            .map(|i| self.windows[i].keys.len())
            .unwrap_or(0)
    }

    /// How many key events `win`'s queue has dropped to overflow.
    pub fn dropped_keys(&self, win: WinId) -> u32 {
        self.index_of(win)
            .map(|i| self.windows[i].keys.dropped())
            .unwrap_or(0)
    }

    /// Drop every queued key event for `win`.
    #[cfg(test)]
    pub fn clear_keys(&mut self, win: WinId) -> bool {
        match self.index_of(win) {
            Some(idx) => {
                self.windows[idx].keys.clear();
                true
            }
            None => false,
        }
    }

    // ------------------------------------------------------------- chrome

    /// Replace the wallpaper and mark the whole screen damaged.
    pub fn set_wallpaper(&mut self, wallpaper: Wallpaper) {
        self.wallpaper = wallpaper;
        self.damage.mark_all();
    }


    /// Replace the frame/cursor colours and mark every window damaged.
    pub fn set_theme(&mut self, theme: Theme) {
        self.theme = theme;
        let frames: Vec<Rect> = self.windows.iter().map(|w| w.frame).collect();
        for frame in frames {
            self.damage_rect(frame);
        }
        if self.cursor_visible {
            self.damage_rect(Self::cursor_rect(
                self.pointer.x,
                self.pointer.y,
                self.cursor_hot,
            ));
        }
    }


    /// Set the title-bar height for windows created from now on.
    ///
    /// A window's client surface is sized when the window is created, so this
    /// is refused while any window exists: destroy them, set the height, create
    /// them again. `0` or less and anything above [`MAX_TITLE_BAR_H`] are
    /// refused as well. Returns whether the height was applied.
    #[cfg(test)]
    pub fn set_title_bar_height(&mut self, height: i32) -> bool {
        if !self.windows.is_empty() || height < 1 || height > MAX_TITLE_BAR_H {
            return false;
        }
        if self.title_bar_h != height {
            self.title_bar_h = height;
            self.damage.mark_all();
        }
        true
    }

    /// The title-bar height new windows get.
    #[cfg(test)]
    pub fn title_bar_height(&self) -> i32 {
        self.title_bar_h
    }

    /// Replace the cursor sprite: `0` transparent, `1` outline, `2` fill, one
    /// byte per pixel, `CURSOR_W` x `CURSOR_H`. Any other value is refused.
    /// The sprite keeps its hotspot; see [`set_cursor_hotspot`](Compositor::set_cursor_hotspot).
    #[cfg(test)]
    pub fn set_cursor_sprite(&mut self, rows: &[[u8; CURSOR_W]; CURSOR_H]) -> bool {
        if rows.iter().any(|row| row.iter().any(|&v| v > 2)) {
            return false;
        }
        self.cursor_sprite = *rows;
        if self.cursor_visible {
            self.damage_rect(Self::cursor_rect(
                self.pointer.x,
                self.pointer.y,
                self.cursor_hot,
            ));
        }
        true
    }

    /// The cursor sprite in use.
    #[cfg(test)]
    pub fn cursor_sprite(&self) -> &[[u8; CURSOR_W]; CURSOR_H] {
        &self.cursor_sprite
    }

    /// Set which sprite pixel sits under the pointer position. Refused when it
    /// is outside the sprite.
    #[cfg(test)]
    pub fn set_cursor_hotspot(&mut self, x: i32, y: i32) -> bool {
        if x < 0 || y < 0 || x >= CURSOR_W as i32 || y >= CURSOR_H as i32 {
            return false;
        }
        if self.cursor_hot != (x, y) {
            let before = Self::cursor_rect(self.pointer.x, self.pointer.y, self.cursor_hot);
            self.cursor_hot = (x, y);
            if self.cursor_visible {
                self.damage_rect(before);
                self.damage_rect(Self::cursor_rect(
                    self.pointer.x,
                    self.pointer.y,
                    self.cursor_hot,
                ));
            }
        }
        true
    }

    /// The sprite pixel that sits under the pointer position.
    #[cfg(test)]
    pub fn cursor_hotspot(&self) -> (i32, i32) {
        self.cursor_hot
    }
}

/// `title` cut to `TITLE_MAX` bytes on a char boundary.
#[cfg(test)]
fn truncate_title(title: &str) -> String {
    String::from(title_prefix(title))
}

fn title_prefix(title: &str) -> &str {
    if title.len() <= TITLE_MAX {
        return title;
    }
    let mut end = TITLE_MAX;
    while end > 0 && !title.is_char_boundary(end) {
        end -= 1;
    }
    &title[..end]
}


// ---------------------------------------------------------------------------
// Kernel-facing free functions over one global compositor.
//
// Desktop thread only (the shell thread on the BSP), exactly like
// `input::fb`'s console: no lock is taken and none is needed, because nothing
// else touches this state. Every function is a no-op returning `None`/`false`
// or [`WmError::NotInitialised`] until [`init_with_ownership`] succeeds.
// ---------------------------------------------------------------------------

struct WmCell(UnsafeCell<Option<Compositor>>);

// SAFETY: single-owner global, documented above; the kernel never calls these
// from an interrupt handler or a second CPU.
unsafe impl Sync for WmCell {}

static WM: WmCell = WmCell(UnsafeCell::new(None));

/// Set while a `&mut Compositor` is live. A second entry is refused rather than
/// allowed to alias the cell: the kernel-facing `handle_key` invokes a
/// [`KeyHandler`] only after its own borrow has ended, so a handler calling
/// back in starts a fresh borrow, and this flag is the backstop that turns a
/// future callback-added-inside-a-borrow into a refusal instead of UB.
static BORROWED: AtomicBool = AtomicBool::new(false);

/// How many times [`with`] or [`init_with_ownership`] refused a re-entrant entry.
static REENTRANCY_REFUSALS: AtomicU32 = AtomicU32::new(0);

/// Set for the whole life of an installed compositor, from inside the
/// borrow-protected transitions. `is_ready` cannot answer an ownership
/// question: it is false both for "nothing installed" and for "a borrow is
/// live", and a caller deciding who owns the screen must not conflate the
/// two. This flag is maintained exactly where the compositor enters and
/// leaves the global, so a live borrow cannot hide an installed one.
static INSTALLED: AtomicBool = AtomicBool::new(false);

/// Which initial-boot compositor step was refused while [`INITIAL_PAINT_ACTIVE`]
/// was armed. Reported once with the compositor borrow released so the boot
/// path logs the exact cause before rolling back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitialRefusal {
    /// First-frame `damage_all` borrow was refused.
    Damage,
    /// First-frame terminal `focus` was refused.
    Focus,
    /// First-frame `set_cursor_visible` borrow was refused.
    Cursor,
}

// Initial session painting and boot-critical setup (`focus`,
// `set_cursor_visible`, `damage_all`) are checked outside boot's extracted
// fixture body. The desktop owner arms this before its first bar paint. A
// refusal blocks all transfers until rollback; an unrefused presentation
// attempt ends this phase.
const INITIAL_PAINT_ACTIVE: u8 = 1;
const INITIAL_PAINT_REFUSED: u8 = 2;
const INITIAL_DAMAGE_LOG: u8 = 4;
const INITIAL_FOCUS_LOG: u8 = 8;
const INITIAL_CURSOR_LOG: u8 = 16;
const INITIAL_LOG_MASK: u8 = INITIAL_DAMAGE_LOG | INITIAL_FOCUS_LOG | INITIAL_CURSOR_LOG;
static INITIAL_PAINT: AtomicU8 = AtomicU8::new(0);

pub fn begin_initial_paint(report_refusal: fn(InitialRefusal)) -> bool {
    INITIAL_PAINT.store(INITIAL_PAINT_ACTIVE, Ordering::Relaxed);
    #[cfg(test)]
    if BEGIN_INITIAL_PAINT_REFUSAL.swap(false, Ordering::Relaxed) {
        return refused_borrow_for_test::<()>().is_some();
    }
    with(|c| c.initial_refusal_reporter = Some(report_refusal)).is_some()
}

pub fn refuse_initial_paint() {
    INITIAL_PAINT.fetch_or(INITIAL_PAINT_REFUSED, Ordering::Relaxed);
}

/// Take one pending diagnostic bit; the refusal remains sticky until rollback.
fn take_initial_log_flag(flag: u8) -> bool {
    INITIAL_PAINT.fetch_and(!flag, Ordering::Relaxed) & flag != 0
}


/// How many re-entrant entries have been refused. Zero in a correct program.
/// `compose_and_present` holds this borrow across the blit; the blit does not
/// re-enter `wm`. Every other path releases the borrow before calling out.
#[cfg(test)]
pub fn reentrancy_refusals() -> u32 {
    REENTRANCY_REFUSALS.load(Ordering::Relaxed)
}

// Fault injection uses a real nested `with` so the borrow guard, rather than
// a fake paint result, supplies the refusal. These hooks never enter a
// production kernel build; a guard disarms them when a host assertion unwinds.
#[cfg(test)]
static BEGIN_INITIAL_PAINT_REFUSAL: AtomicBool = AtomicBool::new(false);
#[cfg(test)]
static SURFACE_REFUSAL_AFTER: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
static FOCUS_REFUSAL: AtomicBool = AtomicBool::new(false);
#[cfg(test)]
static CURSOR_VISIBLE_REFUSAL: AtomicBool = AtomicBool::new(false);
#[cfg(test)]
static DAMAGE_REFUSAL: AtomicBool = AtomicBool::new(false);
#[cfg(test)]
static WINDOW_DAMAGE_REFUSAL: AtomicBool = AtomicBool::new(false);
#[cfg(test)]
static DESTROY_REFUSAL: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
pub struct BorrowRefusal;

#[cfg(test)]
impl Drop for BorrowRefusal {
    fn drop(&mut self) {
        BEGIN_INITIAL_PAINT_REFUSAL.store(false, Ordering::Relaxed);
        SURFACE_REFUSAL_AFTER.store(0, Ordering::Relaxed);
        FOCUS_REFUSAL.store(false, Ordering::Relaxed);
        CURSOR_VISIBLE_REFUSAL.store(false, Ordering::Relaxed);
        DAMAGE_REFUSAL.store(false, Ordering::Relaxed);
        WINDOW_DAMAGE_REFUSAL.store(false, Ordering::Relaxed);
        DESTROY_REFUSAL.store(false, Ordering::Relaxed);
    }
}

/// Refuse the next initial-paint registration borrow once, then recover.
#[cfg(test)]
pub fn refuse_initial_paint_begin_borrow_for_test() -> BorrowRefusal {
    assert!(!BEGIN_INITIAL_PAINT_REFUSAL.swap(true, Ordering::Relaxed));
    assert_eq!(SURFACE_REFUSAL_AFTER.load(Ordering::Relaxed), 0);
    assert!(!FOCUS_REFUSAL.load(Ordering::Relaxed));
    assert!(!CURSOR_VISIBLE_REFUSAL.load(Ordering::Relaxed));
    assert!(!DAMAGE_REFUSAL.load(Ordering::Relaxed));
    assert!(!WINDOW_DAMAGE_REFUSAL.load(Ordering::Relaxed));
    assert!(!DESTROY_REFUSAL.load(Ordering::Relaxed));
    BorrowRefusal
}

/// Refuse the nth following window-surface borrow once, then recover.
#[cfg(test)]
pub fn refuse_surface_borrow_for_test(n: usize) -> BorrowRefusal {
    assert!(n != 0);
    assert!(!BEGIN_INITIAL_PAINT_REFUSAL.load(Ordering::Relaxed));
    assert_eq!(SURFACE_REFUSAL_AFTER.swap(n, Ordering::Relaxed), 0);
    assert!(!FOCUS_REFUSAL.load(Ordering::Relaxed));
    assert!(!CURSOR_VISIBLE_REFUSAL.load(Ordering::Relaxed));
    assert!(!DAMAGE_REFUSAL.load(Ordering::Relaxed));
    assert!(!WINDOW_DAMAGE_REFUSAL.load(Ordering::Relaxed));
    assert!(!DESTROY_REFUSAL.load(Ordering::Relaxed));
    BorrowRefusal
}

/// Refuse the next global focus borrow once, then recover.
#[cfg(test)]
pub fn refuse_focus_borrow_for_test() -> BorrowRefusal {
    assert!(!BEGIN_INITIAL_PAINT_REFUSAL.load(Ordering::Relaxed));
    assert_eq!(SURFACE_REFUSAL_AFTER.load(Ordering::Relaxed), 0);
    assert!(!FOCUS_REFUSAL.swap(true, Ordering::Relaxed));
    assert!(!CURSOR_VISIBLE_REFUSAL.load(Ordering::Relaxed));
    assert!(!DAMAGE_REFUSAL.load(Ordering::Relaxed));
    assert!(!WINDOW_DAMAGE_REFUSAL.load(Ordering::Relaxed));
    assert!(!DESTROY_REFUSAL.load(Ordering::Relaxed));
    BorrowRefusal
}

/// Refuse the next global cursor-visibility borrow once, then recover.
#[cfg(test)]
pub fn refuse_cursor_visible_borrow_for_test() -> BorrowRefusal {
    assert!(!BEGIN_INITIAL_PAINT_REFUSAL.load(Ordering::Relaxed));
    assert_eq!(SURFACE_REFUSAL_AFTER.load(Ordering::Relaxed), 0);
    assert!(!FOCUS_REFUSAL.load(Ordering::Relaxed));
    assert!(!CURSOR_VISIBLE_REFUSAL.swap(true, Ordering::Relaxed));
    assert!(!DAMAGE_REFUSAL.load(Ordering::Relaxed));
    assert!(!WINDOW_DAMAGE_REFUSAL.load(Ordering::Relaxed));
    assert!(!DESTROY_REFUSAL.load(Ordering::Relaxed));
    BorrowRefusal
}

/// Refuse the next global full-damage borrow once, then recover.
#[cfg(test)]
pub fn refuse_damage_borrow_for_test() -> BorrowRefusal {
    assert!(!BEGIN_INITIAL_PAINT_REFUSAL.load(Ordering::Relaxed));
    assert_eq!(SURFACE_REFUSAL_AFTER.load(Ordering::Relaxed), 0);
    assert!(!FOCUS_REFUSAL.load(Ordering::Relaxed));
    assert!(!CURSOR_VISIBLE_REFUSAL.load(Ordering::Relaxed));
    assert!(!DAMAGE_REFUSAL.swap(true, Ordering::Relaxed));
    assert!(!WINDOW_DAMAGE_REFUSAL.load(Ordering::Relaxed));
    assert!(!DESTROY_REFUSAL.load(Ordering::Relaxed));
    BorrowRefusal
}

/// Refuse the next global window-damage borrow once, then recover.
#[cfg(test)]
pub fn refuse_window_damage_borrow_for_test() -> BorrowRefusal {
    assert!(!BEGIN_INITIAL_PAINT_REFUSAL.load(Ordering::Relaxed));
    assert_eq!(SURFACE_REFUSAL_AFTER.load(Ordering::Relaxed), 0);
    assert!(!FOCUS_REFUSAL.load(Ordering::Relaxed));
    assert!(!CURSOR_VISIBLE_REFUSAL.load(Ordering::Relaxed));
    assert!(!DAMAGE_REFUSAL.load(Ordering::Relaxed));
    assert!(!WINDOW_DAMAGE_REFUSAL.swap(true, Ordering::Relaxed));
    assert!(!DESTROY_REFUSAL.load(Ordering::Relaxed));
    BorrowRefusal
}

/// Refuse the next global window-destroy borrow once, then recover.
#[cfg(test)]
pub fn refuse_destroy_borrow_for_test() -> BorrowRefusal {
    assert!(!BEGIN_INITIAL_PAINT_REFUSAL.load(Ordering::Relaxed));
    assert_eq!(SURFACE_REFUSAL_AFTER.load(Ordering::Relaxed), 0);
    assert!(!FOCUS_REFUSAL.load(Ordering::Relaxed));
    assert!(!CURSOR_VISIBLE_REFUSAL.load(Ordering::Relaxed));
    assert!(!DAMAGE_REFUSAL.load(Ordering::Relaxed));
    assert!(!WINDOW_DAMAGE_REFUSAL.load(Ordering::Relaxed));
    assert!(!DESTROY_REFUSAL.swap(true, Ordering::Relaxed));
    BorrowRefusal
}

#[cfg(test)]
fn refused_borrow_for_test<R>() -> Option<R> {
    assert_eq!(with(|_| with(|_| ())), Some(None));
    None
}

/// Take the borrow, run `f`, release it. `None` when the compositor is not
/// initialised **or** when a borrow is already live.
fn with<R>(f: impl FnOnce(&mut Compositor) -> R) -> Option<R> {
    if BORROWED.swap(true, Ordering::Acquire) {
        REENTRANCY_REFUSALS.fetch_add(1, Ordering::Relaxed);
        return None;
    }
    // SAFETY: see WmCell; BORROWED is set, so this is the only live `&mut`.
    let slot = unsafe { &mut *WM.0.get() };
    let out = slot.as_mut().map(f);
    BORROWED.store(false, Ordering::Release);
    out
}

/// Initialise the global compositor for `screen`. Allocates the back buffer.
/// A second call with a different screen is refused; with the same screen it
/// is a no-op, so a re-entrant boot path cannot leak a buffer.
#[cfg(all(test, not(target_os = "uefi")))]
pub fn init(screen: ScreenInfo) -> Result<(), WmError> {
    init_with_ownership(screen, &HEAP_PIXELS).map(|_| ())
}

/// Whether a successful [`init_with_ownership`] installed a new compositor or
/// adopted the one already installed for the same screen.
///
/// The session's boot attempt needs this: only an attempt that *installed* the
/// compositor may dispose it on a later failure. Tearing down a compositor
/// that existed before the attempt would destroy state this attempt never
/// owned (first-present rollback design, item 1).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Startup {
    /// This call installed the compositor.
    New,
    /// A compositor for the same screen was already installed.
    Existing,
}

/// Initialise the global compositor, reporting whether it is new to this caller.
pub fn init_with_ownership(
    screen: ScreenInfo,
    alloc: &'static dyn PixelAllocator,
) -> Result<Startup, WmError> {
    if BORROWED.swap(true, Ordering::Acquire) {
        REENTRANCY_REFUSALS.fetch_add(1, Ordering::Relaxed);
        return Err(WmError::Busy);
    }
    // SAFETY: see WmCell; BORROWED is set, so this is the only live `&mut`.
    let slot = unsafe { &mut *WM.0.get() };
    let result = match slot {
        Some(existing) if existing.screen() == screen => Ok(Startup::Existing),
        Some(_) => Err(WmError::AlreadyInitialised),
        None => match Compositor::new_with(screen, alloc) {
            Ok(compositor) => {
                *slot = Some(compositor);
                INITIAL_PAINT.store(0, Ordering::Relaxed);
                INSTALLED.store(true, Ordering::Release);
                Ok(Startup::New)
            }
            Err(e) => Err(e),
        },
    };
    BORROWED.store(false, Ordering::Release);
    result
}

/// Dispose the installed compositor and every surface it owns (EBS-era
/// DESKTOP rollback, design item 4).
///
/// Takes the compositor out of the global under the same `BORROWED`
/// exclusion every other entry point uses, then returns each window's client
/// buffer and the back buffer to the compositor's own allocator — each
/// exactly once, because the compositor is out of the global before any
/// buffer moves and `destroy_window` can no longer reach it. Callers must
/// only invoke this for a compositor their attempt installed (see
/// [`Startup::New`]): disposing a preexisting compositor would free buffers
/// this caller never owned.
///
/// `Err(WmError::Busy)` when the borrow is refused — the caller must report
/// that rather than treat it as a completed cleanup, and nothing referenced
/// is released. `Err(WmError::NotInitialised)` when there is nothing to
/// dispose.
pub fn dispose_owned() -> Result<(), WmError> {
    if BORROWED.swap(true, Ordering::Acquire) {
        REENTRANCY_REFUSALS.fetch_add(1, Ordering::Relaxed);
        return Err(WmError::Busy);
    }
    // SAFETY: see WmCell; BORROWED is set, so this is the only live `&mut`.
    let slot = unsafe { &mut *WM.0.get() };
    let result = match slot.take() {
        Some(compositor) => {
            compositor.dispose();
            INITIAL_PAINT.store(0, Ordering::Relaxed);
            INSTALLED.store(false, Ordering::Release);
            Ok(())
        }
        None => Err(WmError::NotInitialised),
    };
    BORROWED.store(false, Ordering::Release);
    result
}

/// Whether [`init_with_ownership`] has succeeded.
#[cfg(test)]
pub fn is_ready() -> bool {
    with(|_| true).unwrap_or(false)
}

/// Whether a compositor is installed right now, exactly — including while
/// another entry holds the borrow. The ownership question ("does somebody
/// already own the screen?") cannot be answered by `is_ready`, which also
/// answers false for a live borrow; see [`INSTALLED`].
pub fn compositor_installed() -> bool {
    INSTALLED.load(Ordering::Acquire)
}

/// The screen the compositor was initialised for.
pub fn screen() -> Option<ScreenInfo> {
    with(|c| c.screen())
}

/// See [`Compositor::create_window`].
pub fn create_window(title: &str, rect: Rect) -> Result<WinId, WmError> {
    match with(|c| c.create_window(title, rect)) {
        Some(result) => result,
        None => Err(WmError::NotInitialised),
    }
}

/// A framed window whose initializer succeeds before publication. See
/// [`Compositor::create_window_initialized`].
pub fn create_window_initialized<T>(
    title: &str,
    rect: Rect,
    initialize: impl FnOnce(&mut Surface<'_>) -> Result<T, WmError>,
) -> Result<(WinId, T), WmError> {
    create_window_with_initialized(title, rect, WindowKind::Frame, initialize)
}

/// A window of explicit [`WindowKind`] whose initializer succeeds before
/// publication. See [`Compositor::create_window_initialized`].
pub fn create_window_with_initialized<T>(
    title: &str,
    rect: Rect,
    kind: WindowKind,
    initialize: impl FnOnce(&mut Surface<'_>) -> Result<T, WmError>,
) -> Result<(WinId, T), WmError> {
    with(|c| c.create_window_initialized(title, rect, kind, initialize))
        .unwrap_or(Err(WmError::NotInitialised))
}

/// See [`Compositor::create_window_with`].
pub fn create_window_with(title: &str, rect: Rect, kind: WindowKind) -> Result<WinId, WmError> {
    match with(|c| c.create_window_with(title, rect, kind)) {
        Some(result) => result,
        None => Err(WmError::NotInitialised),
    }
}


/// See [`Compositor::destroy_window`].
pub fn destroy_window(win: WinId) -> bool {
    #[cfg(test)]
    if DESTROY_REFUSAL.swap(false, Ordering::Relaxed) {
        return refused_borrow_for_test::<bool>().unwrap_or(false);
    }
    with(|c| c.destroy_window(win)).unwrap_or(false)
}

/// See [`Compositor::window_count`].
#[cfg(test)]
pub fn window_count() -> usize {
    with(|c| c.window_count()).unwrap_or(0)
}


/// See [`Compositor::window_rect`].
pub fn window_rect(win: WinId) -> Option<Rect> {
    with(|c| c.window_rect(win)).flatten()
}

/// See [`Compositor::window_client_rect`].
pub fn window_client_rect(win: WinId) -> Option<Rect> {
    with(|c| c.window_client_rect(win)).flatten()
}

/// See [`Compositor::window_title`]. Clones the title out of the global.
#[cfg(test)]
pub fn window_title(win: WinId) -> Option<String> {
    with(|c| c.window_title(win).map(String::from)).flatten()
}




/// Raise a window without changing keyboard focus.
pub fn raise(win: WinId) -> bool {
    with(|c| c.raise(win)).unwrap_or(false)
}

/// See [`Compositor::focus`].
pub fn focus(win: WinId) -> bool {
    let focused = focus_admitted(win);
    if !focused && INITIAL_PAINT.load(Ordering::Relaxed) & INITIAL_PAINT_ACTIVE != 0 {
        INITIAL_PAINT.fetch_or(INITIAL_PAINT_REFUSED | INITIAL_FOCUS_LOG, Ordering::Relaxed);
    }
    focused
}

fn focus_admitted(win: WinId) -> bool {
    #[cfg(test)]
    if FOCUS_REFUSAL.swap(false, Ordering::Relaxed) {
        return refused_borrow_for_test::<bool>().unwrap_or(false);
    }
    with(|c| c.focus(win)).unwrap_or(false)
}

/// See [`Compositor::focused`].
pub fn focused() -> Option<WinId> {
    with(|c| c.focused()).flatten()
}

/// See [`Compositor::popup_active`]. `None` when no compositor is installed or
/// another entry holds the compositor borrow.
pub fn popup_active(win: WinId) -> Option<bool> {
    with(|c| c.popup_active(win))
}


/// See [`Compositor::with_window_surface`].
pub fn with_window_surface<R>(win: WinId, f: impl FnOnce(&mut Surface<'_>) -> R) -> Option<R> {
    #[cfg(test)]
    if SURFACE_REFUSAL_AFTER.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
        left.checked_sub(1)
    }) == Ok(1) {
        return refused_borrow_for_test();
    }

    with(|c| c.with_window_surface(win, f)).flatten()
}

/// See [`Compositor::damage_window`].
pub fn damage_window(win: WinId) -> bool {
    #[cfg(test)]
    if WINDOW_DAMAGE_REFUSAL.swap(false, Ordering::Relaxed) {
        return refused_borrow_for_test::<bool>().unwrap_or(false);
    }
    with(|c| c.damage_window(win)).unwrap_or(false)
}

/// See [`Compositor::damage_window_rect`].
pub fn damage_window_rect(win: WinId, rect: Rect) -> bool {
    #[cfg(test)]
    if WINDOW_DAMAGE_REFUSAL.swap(false, Ordering::Relaxed) {
        return refused_borrow_for_test::<bool>().unwrap_or(false);
    }
    with(|c| c.damage_window_rect(win, rect)).unwrap_or(false)
}

/// See [`Compositor::damage_all`].
pub fn damage_all() {
    if !damage_all_admitted()
        && INITIAL_PAINT.load(Ordering::Relaxed) & INITIAL_PAINT_ACTIVE != 0
    {
        INITIAL_PAINT.fetch_or(INITIAL_PAINT_REFUSED | INITIAL_DAMAGE_LOG, Ordering::Relaxed);
    }
}

fn damage_all_admitted() -> bool {
    #[cfg(test)]
    if DAMAGE_REFUSAL.swap(false, Ordering::Relaxed) {
        return refused_borrow_for_test::<()>().is_some();
    }
    with(|c| c.damage_all()).is_some()
}

/// See [`Compositor::compose`].
#[cfg(test)]
pub fn compose() -> ComposeReport {
    with(|c| c.compose()).unwrap_or(ComposeReport::EMPTY)
}

/// Compose and transfer while holding the same compositor borrow.
pub fn compose_and_present(
    present: impl FnOnce(&ComposeReport, &[u32], ScreenInfo) -> usize,
) -> usize {
    if INITIAL_PAINT.load(Ordering::Relaxed) & INITIAL_PAINT_REFUSED != 0 {
        if INITIAL_PAINT.load(Ordering::Relaxed) & INITIAL_LOG_MASK != 0 {
            // Copy the function pointer while borrowed, then release the borrow
            // before logging. Failed acquisition leaves the diagnostic pending.
            if let Some(report_refusal) = with(|c| c.initial_refusal_reporter).flatten() {
                if take_initial_log_flag(INITIAL_FOCUS_LOG) {
                    report_refusal(InitialRefusal::Focus);
                }
                if take_initial_log_flag(INITIAL_CURSOR_LOG) {
                    report_refusal(InitialRefusal::Cursor);
                }
                if take_initial_log_flag(INITIAL_DAMAGE_LOG) {
                    report_refusal(InitialRefusal::Damage);
                }
            }
        }
        return 0;
    }
    INITIAL_PAINT.store(0, Ordering::Relaxed);
    with(|c| c.compose_and_present(present)).unwrap_or(0)
}

/// The back buffer and the screen it belongs to.
///
/// Host tests read the buffer while this borrow is held. The kernel blit is
/// [`compose_and_present`], which keeps the same borrow across the transfer.
/// Allocates nothing and takes no framebuffer lock.
#[cfg(test)]
pub fn with_back_buffer<R>(f: impl FnOnce(&[u32], ScreenInfo) -> R) -> Option<R> {
    with(|c| {
        let screen = c.screen();
        f(c.back_buffer(), screen)
    })
}

/// See [`Compositor::back_buffer_pixel`].
pub fn back_buffer_pixel(x: usize, y: usize) -> Option<u32> {
    with(|c| c.back_buffer_pixel(x, y)).flatten()
}

/// Discard interrupted ownership even if no window currently has focus.
pub fn cancel_input() {
    let _ = with(|c| c.cancel_input());
}

/// See [`Compositor::handle_pointer`].
pub fn handle_pointer(dx: i32, dy: i32, buttons: u8) -> PointerState {
    with(|c| c.handle_pointer(dx, dy, buttons)).unwrap_or(PointerState::ORIGIN)
}

/// See [`Compositor::set_pointer`].
pub fn set_pointer(x: i32, y: i32) -> PointerState {
    with(|c| c.set_pointer(x, y)).unwrap_or(PointerState::ORIGIN)
}

/// See [`Compositor::pointer_state`].
pub fn pointer_state() -> PointerState {
    with(|c| c.pointer_state()).unwrap_or(PointerState::ORIGIN)
}

/// See [`Compositor::set_cursor_visible`].
pub fn set_cursor_visible(visible: bool) {
    if !set_cursor_visible_admitted(visible)
        && INITIAL_PAINT.load(Ordering::Relaxed) & INITIAL_PAINT_ACTIVE != 0
    {
        INITIAL_PAINT.fetch_or(INITIAL_PAINT_REFUSED | INITIAL_CURSOR_LOG, Ordering::Relaxed);
    }
}

fn set_cursor_visible_admitted(visible: bool) -> bool {
    #[cfg(test)]
    if CURSOR_VISIBLE_REFUSAL.swap(false, Ordering::Relaxed) {
        return refused_borrow_for_test::<()>().is_some();
    }
    with(|c| c.set_cursor_visible(visible)).is_some()
}

/// See [`Compositor::cursor_visible`].
#[cfg(test)]
pub fn cursor_visible() -> bool {
    with(|c| c.cursor_visible()).unwrap_or(false)
}


/// See [`Compositor::set_key_handler`].
#[cfg(test)]
pub fn set_key_handler(win: WinId, handler: KeyHandler) -> bool {
    with(|c| c.set_key_handler(win, handler)).unwrap_or(false)
}

/// Kernel path for one key event. The route comes from [`Compositor::route_key`].
///
/// The route is decided inside the borrow and the [`KeyHandler`] is invoked
/// only after it has ended, so a handler may call back into `wm::` — that is
/// the whole point of the split, and calling it inside the borrow would alias
/// the compositor cell.
pub fn handle_key(ev: &KeyEvent) -> Option<WinId> {
    let route = with(|c| c.route_key(ev))?;
    match route {
        KeyRoute::Handler(id, handler) => {
            handler(id, ev);
            Some(id)
        }
        KeyRoute::Consumed(id) | KeyRoute::Queued(id) => Some(id),
        KeyRoute::Nowhere => None,
    }
}

/// See [`Compositor::poll_key`].
pub fn poll_key(win: WinId) -> Option<KeyEvent> {
    with(|c| c.poll_key(win)).flatten()
}

/// Whether `ev` is the window manager's own focus chord: `Alt+Tab`, which it
/// consumes to cycle focus and never queues.
///
/// The input path asks this before it offers an event's byte to the launcher,
/// because `aios_ps2kbd::shell_byte` reports a plain Tab for it (it answers
/// `0x09` before it looks at modifiers) and the launcher would otherwise open
/// its menu on a focus switch.
pub fn is_focus_chord(ev: &KeyEvent) -> bool {
    ev.key == Key::Tab
        && ev.mods.alt
        && matches!(
            ev.action,
            aios_ps2kbd::Action::Press | aios_ps2kbd::Action::Repeat
        )
}

/// See [`Compositor::poll_key_byte`].
pub fn poll_key_byte(win: WinId) -> Option<u8> {
    with(|c| c.poll_key_byte(win)).flatten()
}

/// See [`Compositor::pending_keys`].
#[cfg(test)]
pub fn pending_keys(win: WinId) -> usize {
    with(|c| c.pending_keys(win)).unwrap_or(0)
}

/// See [`Compositor::dropped_keys`].
pub fn dropped_keys(win: WinId) -> u32 {
    with(|c| c.dropped_keys(win)).unwrap_or(0)
}


/// See [`Compositor::set_wallpaper`].
pub fn set_wallpaper(wallpaper: Wallpaper) {
    with(|c| c.set_wallpaper(wallpaper));
}


/// See [`Compositor::set_theme`].
pub fn set_theme(theme: Theme) {
    with(|c| c.set_theme(theme));
}

#[cfg(test)]
mod opaque_checks {
    use super::*;

    fn mix(c: &mut Compositor, win: WinId, salt: u32) {
        c.with_window_surface(win, |s| {
            for y in 0..s.height() {
                for x in 0..s.width() {
                    let color = (x as u32 * 7_919 ^ y as u32 * 65_539) ^ salt;
                    s.fill_rect(x, y, 1, 1, color);
                }
            }
        }).unwrap();
    }

    #[test]
    fn clipped_rows_match_all_layers() {
        let mut total = 0;
        let mut fast = 0;
        let mut slow = 0;
        let mut under = 0;
        for format in [PixelFormat::GOP_RGB, PixelFormat::GOP_BGR, PixelFormat::Bgra8888] {
            let screen = ScreenInfo::new(233, 147, format);
            let mut c = Compositor::new(screen).unwrap();
            c.set_wallpaper(Wallpaper::Checker { a: Rgb::BLACK, b: Rgb::WHITE, cell: 7 });
            let low = c.create_window_with("paper", Rect::new(-17,-11,199,143), WindowKind::Panel).unwrap();
            let frame = c.create_window("Overlay", Rect::new(41,16,167,101)).unwrap();
            let strip = c.create_window_with("edge",Rect::new(103,41,147,47),WindowKind::Panel).unwrap();
            mix(&mut c,low,0x0000_f336);
            mix(&mut c,frame,0x6521_3400);
            mix(&mut c,strip,0xff95_00a5);
            c.set_cursor_visible(true);
            assert!(c.set_cursor_hotspot(4, 5));
            c.set_pointer(104,43);
            c.compose();
            let whole = Rect::new(0,0,screen.width as u32,screen.height as u32);
            assert_eq!(c.covered_base(whole),None);
            for r in [
                Rect::new(-1,0,3,2), Rect::new(232,146,2,1),
                Rect::new(0,0,0,2), Rect::new(0,0,u32::MAX,u32::MAX),
            ] {
                assert_eq!(c.covered_base(r),None);
            }
            for round in 0..4 {
                if round == 1 { assert!(c.raise(low)); }
                if round == 2 { assert!(c.focus(frame)); }
                if round == 3 {
                    assert!(c.destroy_window(low));
                    c.set_cursor_visible(false);
                }
                c.compose();
                let set = |c: &mut Compositor, key: u32| {
                    mix(c,frame,0x8baa_0000 ^ key);
                    mix(c,strip,0x855a_0101 ^ key);
                    if round < 3 { mix(c,low,0x0000_f336 ^ key); }
                    c.wallpaper = Wallpaper::Checker {
                        a: Rgb::BLACK, b: Rgb::rgb(key as u8,124,254), cell: 7
                    };
                };
                set(&mut c,0);
                c.paint_layers(whole,None);
                let baseline = c.back_buffer().to_vec();
                set(&mut c,0xf1);
                c.paint_layers(whole,None);
                let expected = c.back_buffer().to_vec();
                assert!(baseline != expected);
                let client = c.window_client_rect(frame).unwrap();
                for i in 0..128 {
                    let clip = match i {
                        0 => client,
                        1 => Rect::new(client.x,client.y,1,1),
                        2 => Rect::new(client.right()-1,client.bottom()-1,1,1),
                        3 => Rect::new(client.x-1,client.y,client.w+1,client.h),
                        4 => Rect::new(0,0,182,132),
                        5 => Rect::new(100,40,31,12),
                        6 => Rect::new(103,41,130,47),
                        7 => whole,
                        _ => {
                            let x = (i * 53 % 233) as i32;
                            let y = (i * 61 % 147) as i32;
                            Rect::new(x,y,1+(i*37%81),1+(i*47%51)).clip_to_screen(&screen).unwrap()
                        }
                    };
                    // Start from the old composition. Change every client,
                    // then require new pixels inside the clip only.
                    set(&mut c,0);
                    c.paint_layers(whole,None);
                    set(&mut c,0xf1);
                    let base = c.covered_base(clip);
                    if let Some(k) = base {
                        fast += 1;
                        if c.windows[k+1..].iter().any(|w| w.frame.intersect(&clip).is_some()) {
                            under += 1;
                        }
                    } else {
                        slow += 1;
                    }
                    c.paint(clip);
                    for (pos,&word) in c.back_buffer().iter().enumerate() {
                        let (x,y) = ((pos%screen.width) as i32,(pos/screen.width) as i32);
                        let want = if clip.contains(x,y) { expected[pos] } else { baseline[pos] };
                        assert_eq!(word,want,"at {x},{y} in {clip:?} round {round}/{i}");
                    }
                    total += 1;
                }
                c.damage_rect(client);
                assert_eq!(c.compose_and_present(|r,_,_| r.pixels-1),0);
                let retry = c.compose();
                assert!(retry.full && retry.pixels==screen.words() && c.back_buffer()==expected);
            }
        }
        assert_eq!(total,1536);
        assert!(fast>100 && slow>100 && under>5);
        println!("OPAQUE_MATCH total={total} fast={fast} slow={slow} occluded={under}");
    }

    #[test]
    fn camera_region_cost() {
        use std::{hint::black_box, time::Instant};
        let screen = ScreenInfo::new(1280,800,PixelFormat::GOP_BGR);
        let mut c = Compositor::new(screen).unwrap();
        let w = c.create_window("System info",Rect::new(12,242,490,544)).unwrap();
        mix(&mut c,w,0x1020_3040);
        let client = c.window_client_rect(w).unwrap();
        let clip = Rect::new(client.x+16,client.y+332,472,181);
        assert_eq!(c.covered_base(clip),Some(0));
        c.compose();
        let mut timed = |direct: bool| {
            let t = Instant::now();
            for _ in 0..64 {
                if direct { c.paint(black_box(clip)); } else { c.paint_layers(black_box(clip),None); }
                black_box(c.back_buffer());
            }
            (t.elapsed().as_nanos(),c.back_buffer().to_vec())
        };
        let mut original = [0u128;6];
        let mut reduced = original;
        for i in 0..6 {
            let a=timed(i%2!=0);
            let b=timed(i%2==0);
            assert!(a.1==b.1);
            (original[i],reduced[i]) = if i%2==0 { (a.0,b.0) } else { (b.0,a.0) };
        }
        original.sort_unstable();
        reduced.sort_unstable();
        let ns=|arr: [u128;6]| (arr[2]+arr[3])/128;
        println!("OPAQUE_CPU pixels=85432 original_ns={} reduced_ns={}",ns(original),ns(reduced));
    }
}
