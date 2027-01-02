//! Original small bitmap artwork and dock tokens for MEOW OS.
//!
//! Pure `no_std`, no float, no heap allocation, no `unsafe`, no scratch
//! buffers: every pixel writes directly through [`Surface::fill_rect`] so
//! clipping and stride boundaries are always respected.

use aios_text_render::Surface;

use super::Rgb;

/// Width and height of the top-bar MEOW cat emblem at scale 1, in pixels.
pub const CAT_MARK_SIZE: usize = 8;

/// Width and height of a launcher application icon at scale 1, in pixels.
pub const ICON_SIZE: usize = 8;

/// Width and height of a launcher dock icon tile at scale 1 (1px padding
/// around the 8x8 icon, with 1px chamfered corners).
pub const TILE_SIZE: usize = 10;

/// Alpine sage green for active/open launcher state indicators (6.0:1 on
/// warm alabaster `#faf7f2`).
pub const OPEN_SAGE: Rgb = Rgb::rgb(38, 107, 77);

/// Warm stone keycap surface behind launcher shortcut digits (4.67:1 against
/// terracotta `#b84a27`, 7.0:1 against warm slate `#545049`).
pub const KEYCAP_BG: Rgb = Rgb::rgb(243, 239, 231);

/// Subtle warm stone border around launcher keycaps.
pub const KEYCAP_BORDER: Rgb = Rgb::rgb(212, 204, 192);

/// Slate outer border for the floating launcher panel.
pub const DOCK_BORDER: Rgb = Rgb::rgb(98, 112, 132);

/// Subtle warm top rim highlight inside the launcher panel.
pub const DOCK_RIM: Rgb = Rgb::rgb(255, 253, 249);

/// Quiet warm stone divider hairline inside the launcher and info cards.
pub const DOCK_DIVIDER: Rgb = Rgb::rgb(222, 215, 203);

/// Original 8x8 geometric MEOW cat emblem bitmask.
///
/// Bit `col` (`1 << col`) corresponds to column `col`, matching
/// `aios_text_render`'s glyph bit layout. Pointed ears sit at cols 1 and 6,
/// bright cutout eyes at `(2, 3)` and `(5, 3)`, and the cheek spans full width
/// on row 4 so `(0, 4)` is lit.
pub const CAT_MARK: [u8; CAT_MARK_SIZE] = [
    0b0100_0010, // .#....#.  pointed ears
    0b1110_0111, // ###..###  ear bases
    0b1111_1111, // ########  brow
    0b1101_1011, // ##.##.##  eyes at cols 2 and 5
    0b1111_1111, // ########  cheeks
    0b1110_0111, // ###..###  muzzle cutout at cols 3 and 4
    0b0111_1110, // .######.  rounded jaw
    0b0011_1100, // ..####..  chin
];

/// Draw the 8x8 MEOW cat emblem with its top-left corner at `(x, y)`, scaled
/// by `scale` pixels per art pixel, in `color`.
pub fn draw_cat_mark(surface: &mut Surface<'_>, x: usize, y: usize, color: Rgb, scale: usize) {
    if scale == 0 {
        return;
    }
    let px = color.to_pixel(surface.format());
    for (row_idx, &bits) in CAT_MARK.iter().enumerate() {
        if bits == 0 {
            continue;
        }
        let py = y.saturating_add(row_idx.saturating_mul(scale));
        for col in 0..CAT_MARK_SIZE {
            if bits & (1 << col) != 0 {
                surface.fill_rect(
                    x.saturating_add(col.saturating_mul(scale)),
                    py,
                    scale,
                    scale,
                    px,
                );
            }
        }
    }
}

/// Application icons for the dock-inspired launcher rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppIcon {
    /// Deep slate terminal window with alpine-sage prompt and dawn-amber cursor.
    Terminal,
    /// Twilight plum tile with warm sand MEOW cat face and terracotta spark.
    Assistant,
    /// Muted stone-clay folder (uninstalled entry).
    Files,
    /// Muted cool-slate pulse waveform (uninstalled entry).
    Monitor,
}

const ICON_TERMINAL: [[u8; ICON_SIZE]; ICON_SIZE] = [
    [1, 1, 1, 1, 1, 1, 1, 1],
    [0, 0, 0, 0, 0, 0, 0, 0],
    [0, 2, 0, 0, 0, 0, 0, 0],
    [0, 0, 2, 0, 0, 0, 0, 0],
    [0, 0, 0, 2, 0, 0, 0, 0],
    [0, 0, 2, 0, 0, 0, 0, 0],
    [0, 2, 0, 0, 3, 3, 3, 0],
    [0, 0, 0, 0, 0, 0, 0, 0],
];

const ICON_ASSISTANT: [[u8; ICON_SIZE]; ICON_SIZE] = [
    [0, 1, 0, 0, 0, 0, 1, 0],
    [1, 3, 1, 0, 0, 1, 3, 1],
    [1, 1, 1, 1, 1, 1, 1, 1],
    [1, 1, 0, 1, 1, 0, 1, 1],
    [1, 1, 1, 1, 1, 1, 1, 1],
    [1, 1, 1, 2, 2, 1, 1, 1],
    [0, 1, 1, 1, 1, 1, 1, 0],
    [0, 0, 1, 1, 1, 1, 0, 0],
];

const ICON_FILES: [[u8; ICON_SIZE]; ICON_SIZE] = [
    [0, 0, 0, 0, 0, 0, 0, 0],
    [1, 1, 1, 0, 0, 0, 0, 0],
    [1, 2, 2, 2, 2, 2, 2, 0],
    [3, 3, 3, 3, 3, 3, 3, 3],
    [3, 3, 3, 3, 3, 3, 3, 3],
    [3, 3, 1, 1, 1, 1, 3, 3],
    [3, 3, 3, 3, 3, 3, 3, 3],
    [0, 0, 0, 0, 0, 0, 0, 0],
];

const ICON_MONITOR: [[u8; ICON_SIZE]; ICON_SIZE] = [
    [0, 0, 0, 0, 0, 0, 0, 0],
    [0, 0, 0, 0, 2, 0, 0, 0],
    [0, 0, 0, 2, 2, 0, 0, 0],
    [0, 0, 2, 0, 2, 0, 2, 0],
    [3, 2, 0, 0, 0, 2, 0, 3],
    [3, 0, 0, 0, 0, 2, 0, 3],
    [1, 1, 1, 1, 1, 1, 1, 1],
    [0, 0, 0, 0, 0, 0, 0, 0],
];

/// Palette `(tile_bg, color_1, color_2, color_3)` for each launcher app icon.
pub const fn icon_palette(icon: AppIcon) -> (Rgb, Rgb, Rgb, Rgb) {
    match icon {
        AppIcon::Terminal => (
            Rgb::rgb(32, 42, 56),    // deep dawn slate
            Rgb::rgb(82, 97, 121),   // title strip
            Rgb::rgb(108, 201, 159), // alpine sage prompt '>'
            Rgb::rgb(242, 180, 124), // warm dawn amber cursor '_'
        ),
        AppIcon::Assistant => (
            Rgb::rgb(58, 51, 74),    // twilight plum-slate
            Rgb::rgb(242, 214, 179), // warm sand cat silhouette
            Rgb::rgb(199, 89, 56),   // terracotta nose spark
            Rgb::rgb(255, 246, 232), // inner ear gleam
        ),
        AppIcon::Files => (
            Rgb::rgb(220, 213, 201), // muted warm stone (unavailable)
            Rgb::rgb(148, 120, 96),  // muted folder tab
            Rgb::rgb(246, 242, 234), // paper sheet peek
            Rgb::rgb(176, 146, 118), // muted clay body
        ),
        AppIcon::Monitor => (
            Rgb::rgb(212, 217, 224), // muted cool slate (unavailable)
            Rgb::rgb(98, 112, 132),  // muted axis
            Rgb::rgb(156, 108, 92),  // muted terracotta waveform
            Rgb::rgb(130, 142, 158), // subtle ticks
        ),
    }
}

/// Draw a 10x10 chamfered dock tile with the original 8x8 bitmap icon centred
/// inside, top-left at `(x, y)`, scaled by `scale`.
pub fn draw_app_icon_tile(
    surface: &mut Surface<'_>,
    x: usize,
    y: usize,
    icon: AppIcon,
    scale: usize,
) {
    if scale == 0 {
        return;
    }
    let format = surface.format();
    let (tile_bg, c1, c2, c3) = icon_palette(icon);
    let tile_px = tile_bg.to_pixel(format);

    // 10x10 chamfered squircle tile (1-unit corners trimmed).
    surface.fill_rect(
        x.saturating_add(scale),
        y,
        (TILE_SIZE - 2).saturating_mul(scale),
        scale,
        tile_px,
    );
    surface.fill_rect(
        x,
        y.saturating_add(scale),
        TILE_SIZE.saturating_mul(scale),
        (TILE_SIZE - 2).saturating_mul(scale),
        tile_px,
    );
    surface.fill_rect(
        x.saturating_add(scale),
        y.saturating_add((TILE_SIZE - 1).saturating_mul(scale)),
        (TILE_SIZE - 2).saturating_mul(scale),
        scale,
        tile_px,
    );

    let bitmap = match icon {
        AppIcon::Terminal => &ICON_TERMINAL,
        AppIcon::Assistant => &ICON_ASSISTANT,
        AppIcon::Files => &ICON_FILES,
        AppIcon::Monitor => &ICON_MONITOR,
    };
    let p1 = c1.to_pixel(format);
    let p2 = c2.to_pixel(format);
    let p3 = c3.to_pixel(format);
    let ox = x.saturating_add(scale);
    let oy = y.saturating_add(scale);
    for (row_idx, row) in bitmap.iter().enumerate() {
        let py = oy.saturating_add(row_idx.saturating_mul(scale));
        for (col_idx, &cell) in row.iter().enumerate() {
            let px = match cell {
                0 => continue,
                1 => p1,
                2 => p2,
                _ => p3,
            };
            surface.fill_rect(ox.saturating_add(col_idx.saturating_mul(scale)), py, scale, scale, px);
        }
    }
}
