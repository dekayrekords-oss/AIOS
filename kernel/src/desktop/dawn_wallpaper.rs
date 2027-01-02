//! Multi-layered warm dawn mountain-lake wallpaper renderer for MEOW OS.
//!
//! Pure `no_std` integer scanline renderer: no floats, no heap allocation, no
//! `unsafe`, and no scratch pixel buffers. Every scanline computes deterministic
//! screen-space spans purely from `(width, height, y)` and clips each span to
//! the active damage rectangle, so partial 1x1 or offset damage produces
//! bit-for-bit identical pixels to a full-screen repaint while skipping rows
//! and spans outside the clip.
//!
//! Composition is tuned around the default desktop windows (`bar` at top,
//! `terminal` + `info` on the upper-left, optional `assistant` on the right):
//! the rising sun, cloud ribbons and alpine saddle sit clearly in the open
//! right sky, while the mirror lake, pine shorelines, basalt promontory and
//! rim-lit geometric cat silhouette occupy the open lower panorama.

use aios_text_render::PixelFormat;

use super::{Canvas, Rect, Rgb};

// ---------------------------------------------------------------------------
// Dawn Alabaster wallpaper palette (harmonized with MEOW OS reference)
// ---------------------------------------------------------------------------

const SKY_0: Rgb = Rgb::rgb(61, 93, 126); // #3d5d7e zenith slate-blue
const SKY_1: Rgb = Rgb::rgb(107, 137, 166); // #6b89a6 morning sky
const SKY_2: Rgb = Rgb::rgb(180, 185, 194); // #b4b9c2 silver haze
const SKY_3: Rgb = Rgb::rgb(232, 199, 167); // #e8c7a7 warm peach
const SKY_4: Rgb = Rgb::rgb(248, 219, 176); // #f8dbb0 golden apricot
const SKY_5: Rgb = Rgb::rgb(255, 240, 212); // #fff0d4 horizon cream

const SUN_CORE: Rgb = Rgb::rgb(255, 250, 238); // #fffaee
const SUN_DISC: Rgb = Rgb::rgb(255, 246, 224); // #fff6e0
const SUN_GLOW: Rgb = Rgb::rgb(255, 216, 155); // #ffd89b
const SUN_HALO: Rgb = Rgb::rgb(242, 180, 130); // #f2b482

const CLOUD: Rgb = Rgb::rgb(255, 244, 226); // #fff4e2
const CLOUD_SHADE: Rgb = Rgb::rgb(213, 180, 161); // #d5b4a1

const MTN1: Rgb = Rgb::rgb(123, 137, 161); // #7b89a1 distant alpine range
const MTN1_LIT: Rgb = Rgb::rgb(181, 173, 192); // #b5adc0 sunlit distant ridge
const MIST: Rgb = Rgb::rgb(247, 223, 195); // #f7dfc3 valley mist
const MTN2: Rgb = Rgb::rgb(82, 97, 121); // #526179 midground ridges
const MTN2_LIT: Rgb = Rgb::rgb(137, 132, 153); // #898499 sunlit midground ridge
const MTN3: Rgb = Rgb::rgb(56, 70, 91); // #38465b near lake shoulders

const LAKE_0: Rgb = Rgb::rgb(232, 203, 176); // #e8cbb0 warm horizon water
const LAKE_1: Rgb = Rgb::rgb(147, 158, 178); // #939eb2 mid mirror lake
const LAKE_2: Rgb = Rgb::rgb(87, 103, 126); // #57677e deep shoreline water

const HILL: Rgb = Rgb::rgb(36, 50, 66); // #243242 forested foothills & pines
const HILL_NEAR: Rgb = Rgb::rgb(27, 38, 52); // #1b2634 near terraced slope
const FORE_ROCK: Rgb = Rgb::rgb(26, 36, 50); // #1a2432 basalt promontory bevel
const FORE: Rgb = Rgb::rgb(19, 27, 38); // #131b26 foreground silhouette
const CAT: Rgb = Rgb::rgb(15, 21, 30); // #0f151e geometric cat silhouette
const CAT_RIM: Rgb = Rgb::rgb(255, 217, 160); // #ffd9a0 warm dawn rim light

// ---------------------------------------------------------------------------
// Scene geometry in normalized permille (0..=1000)
// ---------------------------------------------------------------------------

/// Sun centre in permille: positioned in the open right sky above the alpine
/// saddle so it remains clearly visible beside the default terminal/info stack.
const SUN_X_PM: i32 = 875;
const SUN_Y_PM: i32 = 435;

/// Lake top and bottom in permille: occupies the open lower band below the
/// default system-info window at 800x600, 1024x768, and 1280x800.
const LAKE_TOP_PM: i32 = 705;
const LAKE_BOT_PM: i32 = 895;

/// Concentric sun halo/disc rings: `(radius_pm, target_color, blend_0_to_256)`.
const SUN_RINGS: [(i32, Rgb, u32); 7] = [
    (220, SUN_HALO, 42),
    (165, SUN_HALO, 76),
    (118, SUN_GLOW, 118),
    (78, SUN_GLOW, 168),
    (50, SUN_DISC, 215),
    (34, SUN_DISC, 248),
    (22, SUN_CORE, 256),
];

/// Layered dawn cloud ribbons: `(cx_pm, cy_pm, rx_pm, ry_pm, alpha_0_to_256)`.
const CLOUDS: [(i32, i32, i32, i32, u32); 4] = [
    (275, 225, 135, 13, 124),
    (865, 175, 115, 12, 136),
    (565, 260, 95, 10, 106),
    (815, 285, 88, 10, 112),
];

/// Distant alpine ridge silhouette (Layer 1).
const MTN1_VERTS: [(i32, i32); 12] = [
    (0, 585),
    (105, 508),
    (205, 556),
    (330, 458),
    (455, 540),
    (575, 482),
    (695, 552),
    (788, 496),
    (852, 556),
    (898, 560),
    (952, 462),
    (1000, 514),
];

/// Sunlit slope facets on Layer 1 peaks.
const MTN1_FACETS: [((i32, i32), (i32, i32), (i32, i32)); 4] = [
    ((330, 458), (402, 516), (368, 535)),
    ((575, 482), (650, 538), (612, 552)),
    ((788, 496), (838, 546), (808, 560)),
    ((952, 462), (912, 534), (938, 556)),
];

/// Midground mountain ridges (Layer 2).
const MTN2_VERTS: [(i32, i32); 11] = [
    (0, 646),
    (92, 578),
    (212, 628),
    (358, 552),
    (496, 636),
    (622, 592),
    (736, 656),
    (818, 608),
    (878, 666),
    (938, 586),
    (1000, 622),
];

/// Sunlit slope facets on Layer 2 peaks.
const MTN2_FACETS: [((i32, i32), (i32, i32), (i32, i32)); 4] = [
    ((358, 552), (435, 610), (398, 625)),
    ((622, 592), (692, 638), (658, 650)),
    ((818, 608), (866, 654), (838, 662)),
    ((938, 586), (898, 646), (924, 660)),
];

/// Near mountain shoulders framing the mirror lake (Layer 3).
const MTN3_LEFT: [(i32, i32); 6] = [
    (0, 718),
    (112, 676),
    (238, 712),
    (355, 686),
    (462, 728),
    (515, 738),
];
const MTN3_RIGHT: [(i32, i32); 3] = [(908, 738), (948, 706), (1000, 684)];
const MTN3_SHORE_PM: i32 = 738;

/// Water shimmer bands in permille of lake depth `(p_top, p_bot, cx_pm, half_w_pm, blend)`.
const LAKE_SHIMMERS: [(u32, u32, i32, i32, u32); 10] = [
    (42, 58, 875, 42, 175),
    (112, 128, 872, 56, 155),
    (194, 210, 880, 34, 145),
    (292, 308, 870, 64, 132),
    (404, 418, 878, 46, 118),
    (530, 544, 868, 72, 98),
    (664, 676, 876, 52, 84),
    // Gentle dawn ripples across the open lower-central lake.
    (148, 160, 480, 42, 92),
    (256, 268, 635, 38, 86),
    (362, 374, 370, 34, 76),
];

/// Forested near foothills (Layer 4).
const HILL_LEFT: [(i32, i32); 6] = [
    (0, 822),
    (110, 796),
    (225, 812),
    (340, 845),
    (455, 895),
    (540, 935),
];
const HILL_RIGHT: [(i32, i32); 5] = [
    (710, 935),
    (790, 875),
    (875, 822),
    (945, 795),
    (1000, 804),
];

/// Sculpted multi-tier evergreen pines: `(cx_pm, base_y_pm, height_pm, half_w_pm)`.
const PINE_TREES: [(i32, i32, i32, i32); 13] = [
    // Left shoreline pine cluster.
    (42, 816, 74, 13),
    (74, 804, 86, 15),
    (106, 800, 62, 11),
    (148, 808, 92, 16),
    (184, 812, 68, 12),
    (232, 820, 78, 14),
    (268, 830, 56, 10),
    (322, 846, 62, 11),
    // Right shoreline pine cluster.
    (828, 858, 66, 12),
    (862, 834, 82, 14),
    (904, 816, 94, 16),
    (942, 804, 72, 13),
    (976, 806, 80, 14),
];

/// Near terraced foreground slope (Layer 5).
const HILL_NEAR_VERTS: [(i32, i32); 7] = [
    (0, 882),
    (140, 862),
    (310, 886),
    (480, 916),
    (660, 922),
    (830, 888),
    (1000, 874),
];

/// Basalt promontory upper bevel (lighter rock face catching dawn light).
const PROMONTORY_BEVEL: [(i32, i32); 8] = [
    (425, 1000),
    (485, 936),
    (545, 902),
    (628, 898),
    (688, 928),
    (760, 956),
    (860, 936),
    (1000, 944),
];

/// Deep foreground bank and promontory shadow across the full width.
const FORE_SHADOW: [(i32, i32); 12] = [
    (0, 926),
    (125, 916),
    (255, 942),
    (380, 968),
    (455, 968),
    (508, 936),
    (558, 908),
    (625, 906),
    (682, 938),
    (765, 964),
    (875, 946),
    (1000, 954),
];

/// Foreground grass/reed silhouettes: `(tip_x, tip_y, base_l_x, base_r_x, base_y)` in permille.
const GRASS_BLADES: [(i32, i32, i32, i32, i32); 7] = [
    (52, 886, 56, 61, 924),
    (76, 882, 68, 73, 922),
    (94, 894, 86, 90, 924),
    (496, 898, 502, 506, 936),
    (512, 890, 515, 519, 926),
    (656, 876, 648, 653, 912),
    (676, 888, 666, 670, 924),
];

/// Cat perch centre in permille: placed in the lower-centre-right overlooking
/// the mirror lake toward the sun, clear of terminal, info, and assistant.
const CAT_X_PM: i32 = 588;
const CAT_Y_PM: i32 = 901;

// ---------------------------------------------------------------------------
// Integer math & span helpers
// ---------------------------------------------------------------------------

#[inline]
const fn sx(permille: i32, w: i32) -> i32 {
    ((permille as i64 * w as i64 + 500) / 1000) as i32
}

#[inline]
const fn sy(permille: i32, h: i32) -> i32 {
    ((permille as i64 * h as i64 + 500) / 1000) as i32
}

/// Exact integer floor square root for `u64`, wholly `no_std`, no float.
#[inline]
fn isqrt_u64(n: u64) -> u64 {
    if n < 2 {
        return n;
    }
    let shift = (63 - n.leading_zeros()) & !1;
    let mut bit = 1u64 << shift;
    let mut rem = n;
    let mut res = 0u64;
    while bit != 0 {
        let trial = res + bit;
        if rem >= trial {
            rem -= trial;
            res = (res >> 1) + bit;
        } else {
            res >>= 1;
        }
        bit >>= 2;
    }
    res
}

/// Piece-wise linear sky colour for scanline `y` in `0..lake_y`.
fn sky_color(y: i32, lake_y: i32) -> Rgb {
    let denom = (lake_y - 1).max(1) as i64;
    let p = ((y as i64 * 1000) / denom).clamp(0, 1000) as u32;
    if p <= 260 {
        SKY_0.lerp(SKY_1, (p * 256) / 260)
    } else if p <= 540 {
        SKY_1.lerp(SKY_2, ((p - 260) * 256) / 280)
    } else if p <= 740 {
        SKY_2.lerp(SKY_3, ((p - 540) * 256) / 200)
    } else if p <= 880 {
        SKY_3.lerp(SKY_4, ((p - 740) * 256) / 140)
    } else {
        SKY_4.lerp(SKY_5, ((p - 880) * 256) / 120)
    }
}

/// Piece-wise linear lake colour for `p` in `0..=1000` (top to bottom of lake).
fn lake_color(p: u32) -> Rgb {
    let p = p.min(1000);
    if p <= 450 {
        LAKE_0.lerp(LAKE_1, (p * 256) / 450)
    } else {
        LAKE_1.lerp(LAKE_2, ((p - 450) * 256) / 550)
    }
}

/// Emit horizontal spans where scanline `y` lies at or below the piecewise
/// linear ridge defined by `verts` (in permille).
#[allow(clippy::too_many_arguments)]
fn fill_ridge_row(
    canvas: &mut Canvas<'_>,
    y: i32,
    verts: &[(i32, i32)],
    w: i32,
    h: i32,
    cx0: i32,
    cx1: i32,
    px: u32,
) {
    let row = y as usize;
    for pair in verts.windows(2) {
        let x0 = sx(pair[0].0, w);
        let y0 = sy(pair[0].1, h);
        let x1 = sx(pair[1].0, w);
        let y1 = sy(pair[1].1, h);
        if x1 <= cx0 || x0 >= cx1 || x1 <= x0 {
            continue;
        }
        if y >= y0 && y >= y1 {
            canvas.fill_span(row, x0, x1, cx0, cx1, px);
        } else if y < y0 && y < y1 {
            continue;
        } else if y0 > y1 {
            // Ridge rises from left to right: fill right side [x_cross, x1).
            let dy = (y0 - y1) as i64;
            let x_cross = x0 + (((x1 - x0) as i64 * (y0 - y) as i64) / dy) as i32;
            canvas.fill_span(row, x_cross, x1, cx0, cx1, px);
        } else {
            // Ridge descends from left to right: fill left side [x0, x_cross).
            let dy = (y1 - y0) as i64;
            let x_cross = x0 + (((x1 - x0) as i64 * (y - y0) as i64 + dy - 1) / dy) as i32;
            canvas.fill_span(row, x0, x_cross.max(x0 + 1), cx0, cx1, px);
        }
    }
}

/// Emit one clipped horizontal span on scanline `y` for a screen-space triangle.
#[allow(clippy::too_many_arguments)]
fn fill_tri_row(
    canvas: &mut Canvas<'_>,
    y: i32,
    mut a: (i32, i32),
    mut b: (i32, i32),
    mut c: (i32, i32),
    cx0: i32,
    cx1: i32,
    px: u32,
) {
    if a.1 > b.1 {
        core::mem::swap(&mut a, &mut b);
    }
    if b.1 > c.1 {
        core::mem::swap(&mut b, &mut c);
    }
    if a.1 > b.1 {
        core::mem::swap(&mut a, &mut b);
    }
    if y < a.1 || y > c.1 || a.1 == c.1 {
        return;
    }
    let long_dy = (c.1 - a.1) as i64;
    let x_long = a.0 + (((c.0 - a.0) as i64 * (y - a.1) as i64) / long_dy) as i32;
    let x_short = if y < b.1 {
        let dy = (b.1 - a.1) as i64;
        a.0 + (((b.0 - a.0) as i64 * (y - a.1) as i64) / dy) as i32
    } else if c.1 > b.1 {
        let dy = (c.1 - b.1) as i64;
        b.0 + (((c.0 - b.0) as i64 * (y - b.1) as i64) / dy) as i32
    } else {
        b.0
    };
    let left = x_long.min(x_short);
    let right = x_long.max(x_short) + 1;
    canvas.fill_span(y as usize, left, right, cx0, cx1, px);
}

/// Emit a 1-to-2px warm highlight span along a descending/ascending edge segment.
#[allow(clippy::too_many_arguments)]
fn fill_edge_rim_row(
    canvas: &mut Canvas<'_>,
    y: i32,
    a: (i32, i32),
    b: (i32, i32),
    thickness: i32,
    cx0: i32,
    cx1: i32,
    px: u32,
) {
    let (top, bot) = if a.1 <= b.1 { (a, b) } else { (b, a) };
    if y < top.1 || y > bot.1 {
        return;
    }
    let row = y as usize;
    if top.1 == bot.1 {
        let left = top.0.min(bot.0);
        let right = top.0.max(bot.0) + 1;
        canvas.fill_span(row, left, right, cx0, cx1, px);
        return;
    }
    let dy = (bot.1 - top.1) as i64;
    let x0 = top.0 + (((bot.0 - top.0) as i64 * (y - top.1) as i64) / dy) as i32;
    let y_next = (y + 1).min(bot.1);
    let x1 = top.0 + (((bot.0 - top.0) as i64 * (y_next - top.1) as i64) / dy) as i32;
    let left = x0.min(x1);
    let right = x0.max(x1) + thickness.max(1);
    canvas.fill_span(row, left, right, cx0, cx1, px);
}

/// Paint one scanline of a 3-tier sculpted evergreen pine silhouette.
#[allow(clippy::too_many_arguments)]
fn paint_pine_row(
    canvas: &mut Canvas<'_>,
    y: i32,
    cx: i32,
    base_y: i32,
    tree_h: i32,
    half_w: i32,
    cx0: i32,
    cx1: i32,
    px: u32,
) {
    let tip_y = base_y - tree_h;
    if y < tip_y || y > base_y || tree_h <= 2 || half_w <= 0 {
        return;
    }
    if cx + half_w < cx0 || cx - half_w >= cx1 {
        return;
    }
    // Upper crown tier (0%..44% of height, 55% of full half-width).
    let t1_bot = tip_y + (tree_h * 44) / 100;
    let w1 = (half_w * 55 / 100).max(1);
    if y <= t1_bot {
        fill_tri_row(
            canvas,
            y,
            (cx, tip_y),
            (cx - w1, t1_bot),
            (cx + w1, t1_bot),
            cx0,
            cx1,
            px,
        );
    }
    // Middle tier (26%..74% of height, 80% of full half-width).
    let t2_top = tip_y + (tree_h * 26) / 100;
    let t2_bot = tip_y + (tree_h * 74) / 100;
    let w2 = (half_w * 80 / 100).max(1);
    if y >= t2_top && y <= t2_bot {
        fill_tri_row(
            canvas,
            y,
            (cx, t2_top),
            (cx - w2, t2_bot),
            (cx + w2, t2_bot),
            cx0,
            cx1,
            px,
        );
    }
    // Lower skirt tier (52%..100% of height, 100% half-width).
    let t3_top = tip_y + (tree_h * 52) / 100;
    if y >= t3_top {
        fill_tri_row(
            canvas,
            y,
            (cx, t3_top),
            (cx - half_w, base_y),
            (cx + half_w, base_y),
            cx0,
            cx1,
            px,
        );
    }
}

/// Paint one scanline of the perched geometric cat silhouette facing right
/// toward the rising dawn sun, with a curved tail and warm golden rim light.
#[allow(clippy::too_many_arguments)]
fn paint_cat_row(
    canvas: &mut Canvas<'_>,
    y: i32,
    w: i32,
    h: i32,
    cx0: i32,
    cx1: i32,
    px_cat: u32,
    px_rim: u32,
) {
    // Aspect-preserving height scaled to screen height, capped on narrow screens.
    let cat_h = ((h * 66) / 1000).min((w * 180) / 1000);
    if cat_h < 6 {
        return;
    }
    let perch_x = sx(CAT_X_PM, w);
    let perch_y = sy(CAT_Y_PM, h);
    let top_y = perch_y - cat_h;
    if y < top_y || y > perch_y {
        return;
    }
    let bound = (cat_h * 55) / 100 + 2;
    if perch_x + bound < cx0 || perch_x - bound >= cx1 {
        return;
    }

    // Local unit helper: 100 units == cat_h, +x right (toward sun), -y up.
    let pt = |ux: i32, uy: i32| -> (i32, i32) {
        (
            perch_x + (ux * cat_h) / 100,
            perch_y + (uy * cat_h) / 100,
        )
    };

    // Seated torso & haunch (quad split into two triangles).
    let base_l = pt(-24, 0);
    let base_r = pt(16, 0);
    let neck_l = pt(-12, -58);
    let neck_r = pt(14, -58);
    fill_tri_row(canvas, y, neck_l, base_l, base_r, cx0, cx1, px_cat);
    fill_tri_row(canvas, y, neck_l, neck_r, base_r, cx0, cx1, px_cat);

    // Subtle chest contour on sun-facing right side.
    let chest_mid = pt(18, -28);
    fill_tri_row(canvas, y, neck_r, chest_mid, base_r, cx0, cx1, px_cat);

    // Geometric head facing gently toward the sun.
    let head_bl = pt(-11, -56);
    let head_br = pt(15, -56);
    let head_tl = pt(-10, -79);
    let head_tr = pt(16, -77);
    let muzzle = pt(19, -66);
    fill_tri_row(canvas, y, head_tl, head_bl, head_br, cx0, cx1, px_cat);
    fill_tri_row(canvas, y, head_tl, head_tr, head_br, cx0, cx1, px_cat);
    fill_tri_row(canvas, y, head_tr, muzzle, head_br, cx0, cx1, px_cat);

    // Two pointed geometric ears.
    let ear_l_tip = pt(-8, -100);
    let ear_l_in = pt(0, -79);
    fill_tri_row(canvas, y, ear_l_tip, head_tl, ear_l_in, cx0, cx1, px_cat);

    let ear_r_in = pt(4, -79);
    let ear_r_tip = pt(13, -100);
    fill_tri_row(canvas, y, ear_r_tip, ear_r_in, head_tr, cx0, cx1, px_cat);

    // Graceful S-curved tail rising behind the seated haunch (monotone in y).
    let tail_pts = [
        pt(-21, -4),
        pt(-37, -14),
        pt(-44, -29),
        pt(-38, -44),
        pt(-45, -54),
    ];
    let tail_w = (cat_h / 12).max(1);
    for seg in tail_pts.windows(2) {
        let lo = seg[0];
        let hi = seg[1];
        // `hi.1 <= lo.1` because the tail curves upward.
        if y >= hi.1 && y <= lo.1 && lo.1 > hi.1 {
            let dy = (lo.1 - hi.1) as i64;
            let tx = hi.0 + (((lo.0 - hi.0) as i64 * (y - hi.1) as i64) / dy) as i32;
            canvas.fill_span(y as usize, tx - tail_w / 2, tx + (tail_w + 1) / 2 + 1, cx0, cx1, px_cat);
        }
    }

    // Warm horizon dawn rim-light along the sun-facing right profile.
    let rim_t = (cat_h / 38).max(1);
    fill_edge_rim_row(canvas, y, ear_r_tip, head_tr, rim_t, cx0, cx1, px_rim);
    fill_edge_rim_row(canvas, y, head_tr, muzzle, rim_t, cx0, cx1, px_rim);
    fill_edge_rim_row(canvas, y, muzzle, head_br, rim_t, cx0, cx1, px_rim);
    fill_edge_rim_row(canvas, y, neck_r, chest_mid, rim_t, cx0, cx1, px_rim);
    fill_edge_rim_row(canvas, y, chest_mid, base_r, rim_t, cx0, cx1, px_rim);
}

/// Paint the multi-layered warm dawn mountain-lake wallpaper inside `clip`.
pub(super) fn paint(
    canvas: &mut Canvas<'_>,
    width: usize,
    height: usize,
    format: PixelFormat,
    clip: Rect,
) {
    if width == 0 || height == 0 {
        return;
    }
    let w = width as i32;
    let h = height as i32;
    let cx0 = clip.x.max(0);
    let cx1 = clip.right().min(w);
    let cy0 = clip.y.max(0);
    let cy1 = clip.bottom().min(h);
    if cx0 >= cx1 || cy0 >= cy1 {
        return;
    }

    let px_sky0 = SKY_0.to_pixel(format);
    let px_fore = FORE.to_pixel(format);
    if h == 1 {
        canvas.fill_span(0, cx0, cx1, cx0, cx1, px_sky0);
        return;
    }
    if h == 2 {
        for y in cy0..cy1 {
            let px = if y == 0 { px_sky0 } else { px_fore };
            canvas.fill_span(y as usize, cx0, cx1, cx0, cx1, px);
        }
        return;
    }

    let lake_y = sy(LAKE_TOP_PM, h).clamp(1, h - 1);
    let lake_bot = sy(LAKE_BOT_PM, h).clamp(lake_y + 1, h);
    let lake_span = (lake_bot - lake_y).max(1) as i64;

    let sun_x = sx(SUN_X_PM, w);
    let sun_y = sy(SUN_Y_PM, h);
    let base_r = w.min(h);
    let max_sun_r = (base_r * SUN_RINGS[0].0) / 1000;

    let mtn1_top = sy(458, h);
    let mist1_top = sy(510, h);
    let mist1_span = (lake_y - mist1_top).max(1);

    let mtn2_top = sy(552, h);
    let mist2_top = sy(605, h);
    let mist2_span = (lake_y - mist2_top).max(1);

    let mtn3_top = sy(676, h);
    let mtn3_shore = sy(MTN3_SHORE_PM, h);

    let pine_top = sy(710, h);
    let hill_top = sy(795, h);
    let near_top = sy(862, h);
    let rock_top = sy(876, h);

    let px_mtn3 = MTN3.to_pixel(format);
    let px_hill = HILL.to_pixel(format);
    let px_hill_near = HILL_NEAR.to_pixel(format);
    let px_rock = FORE_ROCK.to_pixel(format);
    let px_cat = CAT.to_pixel(format);
    let px_cat_rim = CAT_RIM.to_pixel(format);
    let px_rock_rim = FORE_ROCK.lerp(CAT_RIM, 145).to_pixel(format);

    let crest_a = (sx(545, w), sy(902, h));
    let crest_b = (sx(628, w), sy(898, h));
    let crest_c = (sx(688, w), sy(928, h));

    for y in cy0..cy1 {
        let row = y as usize;

        // Guarantee exact top zenith and bottom foreground endpoints for all heights >= 2.
        if y == 0 {
            canvas.fill_span(0, cx0, cx1, cx0, cx1, px_sky0);
            continue;
        }
        if y == h - 1 {
            canvas.fill_span(row, cx0, cx1, cx0, cx1, px_fore);
            continue;
        }

        // -------------------------------------------------------------------
        // 1. Sky, luminous dawn sun + halo, clouds, and alpine mountain layers
        // -------------------------------------------------------------------
        if y < lake_y {
            let sky_col = sky_color(y, lake_y);
            canvas.fill_span(row, cx0, cx1, cx0, cx1, sky_col.to_pixel(format));

            // Concentric sun halo & glowing solar disc.
            let dy_sun = (y - sun_y).abs();
            if dy_sun <= max_sun_r && max_sun_r > 0 {
                let dy2 = (dy_sun as u64) * (dy_sun as u64);
                for &(r_pm, col, alpha) in &SUN_RINGS {
                    let r = (base_r * r_pm) / 1000;
                    if r <= 0 || dy_sun >= r {
                        continue;
                    }
                    let r2 = (r as u64) * (r as u64);
                    let half_w = isqrt_u64(r2 - dy2) as i32;
                    let ring_px = sky_col.lerp(col, alpha).to_pixel(format);
                    canvas.fill_span(row, sun_x - half_w, sun_x + half_w + 1, cx0, cx1, ring_px);
                }
            }

            // Delicate sunlit cloud ribbons.
            for &(cloud_x_pm, cloud_y_pm, rx_pm, ry_pm, alpha) in &CLOUDS {
                let cy_c = sy(cloud_y_pm, h);
                let ry_c = sy(ry_pm, h).max(1);
                let dy_c = (y - cy_c).abs();
                if dy_c >= ry_c {
                    continue;
                }
                let rx_c = sx(rx_pm, w);
                if rx_c <= 0 {
                    continue;
                }
                let cx_c = sx(cloud_x_pm, w);
                let rad_sq = (ry_c as u64) * (ry_c as u64) - (dy_c as u64) * (dy_c as u64);
                let half_w = ((rx_c as i64 * isqrt_u64(rad_sq) as i64) / ry_c as i64) as i32;
                let cloud_col = if y <= cy_c {
                    sky_col.lerp(CLOUD, alpha)
                } else {
                    sky_col.lerp(CLOUD_SHADE, (alpha * 3) / 4)
                };
                canvas.fill_span(
                    row,
                    cx_c - half_w,
                    cx_c + half_w + 1,
                    cx0,
                    cx1,
                    cloud_col.to_pixel(format),
                );
            }

            // Layer 1: distant alpine range with valley atmospheric mist.
            if y >= mtn1_top {
                let mist_t = ((y - mist1_top).clamp(0, mist1_span) as u32 * 145) / mist1_span as u32;
                let m1_px = MTN1.lerp(MIST, mist_t).to_pixel(format);
                fill_ridge_row(canvas, y, &MTN1_VERTS, w, h, cx0, cx1, m1_px);

                let m1_lit_px = MTN1_LIT.lerp(MIST, mist_t).to_pixel(format);
                for &(a, b, c) in &MTN1_FACETS {
                    fill_tri_row(
                        canvas,
                        y,
                        (sx(a.0, w), sy(a.1, h)),
                        (sx(b.0, w), sy(b.1, h)),
                        (sx(c.0, w), sy(c.1, h)),
                        cx0,
                        cx1,
                        m1_lit_px,
                    );
                }
            }

            // Layer 2: midground mountain ridges with lower mist veil.
            if y >= mtn2_top {
                let mist_t = ((y - mist2_top).clamp(0, mist2_span) as u32 * 96) / mist2_span as u32;
                let m2_px = MTN2.lerp(MIST, mist_t).to_pixel(format);
                fill_ridge_row(canvas, y, &MTN2_VERTS, w, h, cx0, cx1, m2_px);

                let m2_lit_px = MTN2_LIT.lerp(MIST, mist_t).to_pixel(format);
                for &(a, b, c) in &MTN2_FACETS {
                    fill_tri_row(
                        canvas,
                        y,
                        (sx(a.0, w), sy(a.1, h)),
                        (sx(b.0, w), sy(b.1, h)),
                        (sx(c.0, w), sy(c.1, h)),
                        cx0,
                        cx1,
                        m2_lit_px,
                    );
                }
            }
        } else {
            // ---------------------------------------------------------------
            // 2. Calm mirror lake, sun reflection column & water shimmer lines
            // ---------------------------------------------------------------
            let p = (((y - lake_y) as i64 * 1000) / lake_span).clamp(0, 1000) as u32;
            let lake_col = lake_color(p);
            canvas.fill_span(row, cx0, cx1, cx0, cx1, lake_col.to_pixel(format));

            if y < lake_bot {
                let fade = 1000 - p;
                // Outer warm sun reflection cone.
                let outer_hw = sx(36 + ((p * 42) / 1000) as i32, w);
                let outer_a = ((150 * fade) / 1000 + 24).min(256);
                let outer_px = lake_col.lerp(SUN_GLOW, outer_a).to_pixel(format);
                canvas.fill_span(row, sun_x - outer_hw, sun_x + outer_hw + 1, cx0, cx1, outer_px);

                // Inner luminous core reflection.
                let inner_hw = sx(18 + ((p * 18) / 1000) as i32, w);
                let inner_a = ((190 * fade) / 1000 + 20).min(256);
                let inner_px = lake_col.lerp(SUN_CORE, inner_a).to_pixel(format);
                canvas.fill_span(row, sun_x - inner_hw, sun_x + inner_hw + 1, cx0, cx1, inner_px);

                // Horizontal water shimmer ripples.
                for &(p_top, p_bot, rx_center, r_hw, blend) in &LAKE_SHIMMERS {
                    if p >= p_top && p <= p_bot {
                        let rx = sx(rx_center, w);
                        let hw = sx(r_hw, w).max(1);
                        let shim_px = lake_col.lerp(CLOUD, blend).to_pixel(format);
                        canvas.fill_span(row, rx - hw, rx + hw + 1, cx0, cx1, shim_px);
                    }
                }
            }
        }

        // -------------------------------------------------------------------
        // 3. Near mountain shoulders framing the upper lake shoreline
        // -------------------------------------------------------------------
        if y >= mtn3_top && y <= mtn3_shore {
            fill_ridge_row(canvas, y, &MTN3_LEFT, w, h, cx0, cx1, px_mtn3);
            fill_ridge_row(canvas, y, &MTN3_RIGHT, w, h, cx0, cx1, px_mtn3);
        }

        // -------------------------------------------------------------------
        // 4. Sculpted evergreen pines & forested near foothills
        // -------------------------------------------------------------------
        if y >= pine_top {
            for &(tx_pm, by_pm, th_pm, hw_pm) in &PINE_TREES {
                paint_pine_row(
                    canvas,
                    y,
                    sx(tx_pm, w),
                    sy(by_pm, h),
                    sy(th_pm, h),
                    sx(hw_pm, w).max(1),
                    cx0,
                    cx1,
                    px_hill,
                );
            }
        }
        if y >= hill_top {
            fill_ridge_row(canvas, y, &HILL_LEFT, w, h, cx0, cx1, px_hill);
            fill_ridge_row(canvas, y, &HILL_RIGHT, w, h, cx0, cx1, px_hill);
        }

        // -------------------------------------------------------------------
        // 5. Near terraced slope, basalt promontory, grass & perched cat
        // -------------------------------------------------------------------
        if y >= near_top {
            fill_ridge_row(canvas, y, &HILL_NEAR_VERTS, w, h, cx0, cx1, px_hill_near);
        }
        if y >= rock_top {
            fill_ridge_row(canvas, y, &PROMONTORY_BEVEL, w, h, cx0, cx1, px_rock);
            fill_edge_rim_row(canvas, y, crest_a, crest_b, 1, cx0, cx1, px_rock_rim);
            fill_edge_rim_row(canvas, y, crest_b, crest_c, 1, cx0, cx1, px_rock_rim);
            fill_ridge_row(canvas, y, &FORE_SHADOW, w, h, cx0, cx1, px_fore);
            for &(tip_x, tip_y, bl_x, br_x, by) in &GRASS_BLADES {
                fill_tri_row(
                    canvas,
                    y,
                    (sx(tip_x, w), sy(tip_y, h)),
                    (sx(bl_x, w), sy(by, h)),
                    (sx(br_x, w), sy(by, h)),
                    cx0,
                    cx1,
                    px_fore,
                );
            }
        }

        // Perched geometric cat silhouette overlooking the mirror lake.
        paint_cat_row(canvas, y, w, h, cx0, cx1, px_cat, px_cat_rim);
    }
}
