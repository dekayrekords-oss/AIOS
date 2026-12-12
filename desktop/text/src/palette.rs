//! The 16-colour ANSI/VGA palette, as packed pixel words.
//!
//! The desktop scaffold this crate replaces had a 16-entry palette whose
//! *comments* were channel-swapped: it labelled `0xFFAA0000` "blue" when, in
//! the `0xAARRGGBB` layout it also declared, that word is red. The values here
//! are the classic VGA set written out correctly and packed through
//! [`PixelFormat::pack`], so a reader can check a channel by reading the
//! triple rather than trusting a comment.

use crate::surface::PixelFormat;

/// The classic VGA/ANSI palette as `(r, g, b)`, index 0..=15.
pub const PALETTE_RGB: [(u8, u8, u8); 16] = [
    (0x00, 0x00, 0x00), // 0  black
    (0xAA, 0x00, 0x00), // 1  red
    (0x00, 0xAA, 0x00), // 2  green
    (0xAA, 0x55, 0x00), // 3  yellow (the classic "brown")
    (0x00, 0x00, 0xAA), // 4  blue
    (0xAA, 0x00, 0xAA), // 5  magenta
    (0x00, 0xAA, 0xAA), // 6  cyan
    (0xAA, 0xAA, 0xAA), // 7  light grey (default foreground)
    (0x55, 0x55, 0x55), // 8  dark grey (bright black)
    (0xFF, 0x55, 0x55), // 9  bright red
    (0x55, 0xFF, 0x55), // 10 bright green
    (0xFF, 0xFF, 0x55), // 11 bright yellow
    (0x55, 0x55, 0xFF), // 12 bright blue
    (0xFF, 0x55, 0xFF), // 13 bright magenta
    (0x55, 0xFF, 0xFF), // 14 bright cyan
    (0xFF, 0xFF, 0xFF), // 15 bright white
];

/// The default foreground index (light grey).
pub const DEFAULT_FG: u8 = 7;
/// The default background index (black).
pub const DEFAULT_BG: u8 = 0;

/// The pixel word for palette index `index`, packed for `format`.
///
/// Only the low four bits of `index` are used, so an out-of-range index wraps
/// to a defined colour instead of panicking.
pub const fn palette_for(format: PixelFormat, index: u8) -> u32 {
    let (r, g, b) = PALETTE_RGB[(index & 0x0F) as usize];
    format.pack(r, g, b)
}

/// The pixel word for palette index `index` in the crate's default format.
pub const fn palette(index: u8) -> u32 {
    palette_for(PixelFormat::Bgra8888, index)
}
