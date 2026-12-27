//! Fixed-point foreground localization and learned appearance recognition.
//! Only the image and the frozen appearance codebook enter classification.
//! This calibration is for one tabletop object on a registered dark mat.
use super::vision_wire::{protected_lane, rgb, Box2, Prediction, Rgb, H, TRAVEL_LANE, UNKNOWN, W};
pub const CELLS: usize = 4;
pub const DIM: usize = 4 * CELLS * CELLS + 6 * 16 + 8;
pub const LABELS: usize = 12;
pub const K: usize = 12;
pub const WEIGHTS: usize = LABELS * K * DIM;
pub const PARAM_BYTES: usize = WEIGHTS + LABELS * 8;
pub type Descriptor = [u8; DIM];
#[inline]
fn lit(p: u16) -> bool {
    p >> 11 >= 8 || (p >> 5) & 63 >= 16 || p & 31 >= 8
}
#[inline]
fn channels(p: u16) -> [u32; 3] {
    [
        ((p >> 11) << 3) as u32,
        ((p >> 5 & 63) << 2) as u32,
        ((p & 31) << 3) as u32,
    ]
}
// A bright side detection cannot explain dark pixels in the travel lane.
// Compare with the registered background independently of the object model.
// The weave repeats every 8 columns and the seam every 20. Their joint
// period is 40. Infer alignment from the image alone, with no scene clock.
fn visible_mat(img: &Rgb, start: usize, end: usize) -> bool {
    fn column(x: usize, y: usize, shift: usize) -> u16 {
        if x == 36 || x == 59 {
            return rgb(2, 12, 7);
        }
        let u = x + shift;
        if (y < 8 || y >= H - 8) && u % 20 < 2 {
            rgb(3, 11, 7)
        } else if y == 7 || y == H - 8 || x == 2 || x == W - 3 {
            rgb(2, 9, 6)
        } else {
            rgb(1, 4 + ((u / 4 + y / 4) & 1) as u16, 4)
        }
    }
    // The inner and outer scan lines reject incorrect alignments cheaply.
    // Only a complete match across the entire interior can allow motion.
    let row_ok = |y: usize, shift: usize| {
        img[y * W + start..y * W + end]
            .iter()
            .enumerate()
            .all(|(i, &p)| p == column(start + i, y, shift))
    };
    (0..40).any(|s| row_ok(8, s) && row_ok(2, s) && (2..H - 2).all(|y| row_ok(y, s)))
}
pub fn describe(img: &Rgb) -> Result<(Box2, Descriptor), Prediction> {
    for y in [0, 1, H - 2, H - 1] {
        for x in [0, 1, W - 2, W - 1] {
            if img[y * W + x] != rgb(18, 48, 27) {
                return Err(Prediction::blind());
            }
        }
    }
    let mut cols = [0u16; W];
    let mut rows = [0u16; H];
    let (mut count, mut pale, mut lum) = (0u32, 0u32, 0u32);
    let mut background_changes = 0;
    for y in 2..H - 2 {
        let line = &img[y * W..y * W + W];
        for x in 2..W - 2 {
            let p = line[x];
            if p != line[x - 1] {
                background_changes += 1
            }
            if lit(p) {
                count += 1;
                cols[x] += 1;
                rows[y] += 1;
                let [r, g, b] = channels(p);
                lum += r.max(g).max(b);
            } else if !matches!(p >> 11, 1..=3)
                || !matches!(p >> 5 & 63, 4..=12)
                || !matches!(p & 31, 4..=7)
            {
                pale += 1
            }
        }
    }
    if background_changes < 400 {
        return Err(Prediction::blind());
    }
    if count == 0 && pale == 0 && visible_mat(img, 2, W - 2) {
        return Err(Prediction {
            label: 0,
            score: 100,
            ..Prediction::default()
        });
    }
    let unknown = Prediction {
        label: UNKNOWN,
        ..Prediction::default()
    };
    if !(36..=2800).contains(&count) {
        return Err(unknown);
    }
    fn range(v: &[u16]) -> Option<(usize, usize)> {
        let a = v.iter().position(|&x| x != 0)?;
        let b = v.iter().rposition(|&x| x != 0)?;
        if b - a < 2 || a <= 2 || b + 3 >= v.len() || v[a..=b].windows(3).any(|w| w == [0; 3]) {
            return None;
        }
        Some((a, b - a + 1))
    }
    let (x, w) = range(&cols).ok_or(unknown)?;
    let (y, h) = range(&rows).ok_or(unknown)?;
    let rect = Box2 {
        x: x as u8,
        y: y as u8,
        w: w as u8,
        h: h as u8,
    };
    // The controller always holds a box crossing the middle of the lane.
    if rect.outside(TRAVEL_LANE) && !visible_mat(img, TRAVEL_LANE.0, TRAVEL_LANE.1) {
        return Err(unknown);
    }
    if w > 56 || h > 56 || count * 5 < (w * h) as u32 || pale > count * 2 {
        return Err(unknown);
    }
    // Normalized foreground color with coverage in each cell, then aspect ratio.
    let mut feature = [0u8; DIM];
    let rescale = ((176 * 256 * count + lum / 2) / lum).clamp(170, 400);
    // Quantiles of exposure-normalized color and per-pixel chromaticity.
    // Large shape changes are common under rotation; small local texture
    // changes must not dominate the metric. All histogram storage is fixed.
    let mut hist = [[0u16; 64]; 6];
    for &p in img
        .chunks_exact(W)
        .skip(2)
        .take(H - 4)
        .flat_map(|row| &row[2..W - 2])
    {
        if !lit(p) {
            continue;
        }
        let chan = channels(p);
        let peak = chan[0].max(chan[1]).max(chan[2]);
        for (j, c) in chan.into_iter().enumerate() {
            hist[j][((c * rescale + 512) >> 10).min(63) as usize] += 1;
            hist[j + 3][((c * 63 + peak / 2) / peak) as usize] += 1;
        }
    }
    for (j, bins) in hist.iter().enumerate() {
        let mut sum = 0u32;
        let mut k = 0;
        for (v, &num) in bins.iter().enumerate() {
            sum += num as u32;
            while k < 16 && (2 * k + 1) as u32 * count <= 32 * sum {
                feature[4 * CELLS * CELLS + j * 16 + k] = (4 * v) as u8;
                k += 1
            }
        }
    }
    for gy in 0..CELLS {
        let y0 = y + gy * h / CELLS;
        let y1 = (y + (gy + 1) * h / CELLS).max(y0 + 1);
        for gx in 0..CELLS {
            let x0 = x + gx * w / CELLS;
            let x1 = (x + (gx + 1) * w / CELLS).max(x0 + 1);
            let mut sums = [0u32; 4];
            for yy in y0..y1 {
                for &p in &img[yy * W + x0..yy * W + x1] {
                    if lit(p) {
                        let [r, g, b] = channels(p);
                        sums[0] += r;
                        sums[1] += g;
                        sums[2] += b;
                        sums[3] += 160;
                    }
                }
            }
            let dim = ((y1 - y0) * (x1 - x0)) as u32;
            let f = 4 * (gy * CELLS + gx);
            for j in 0..3 {
                feature[f + j] = ((sums[j] * rescale + dim * 256) / (dim * 512)).min(127) as u8
            }
            feature[f + 3] = (sums[3] / (dim * 2)) as u8;
        }
    }
    let aspect = (w * 255 / (w + h)) as u8;
    feature[DIM - 8..].fill(aspect);
    Ok((rect, feature))
}
pub fn distance(a: &[u8], b: &[u8]) -> u32 {
    a.iter()
        .zip(b)
        .map(|(&x, &y)| {
            let d = x as i32 - y as i32;
            (d * d) as u32
        })
        .sum()
}
pub fn nearest(x: &Descriptor, centroids: &[u8]) -> (usize, u32, u32) {
    let mut first = u32::MAX;
    let mut second = u32::MAX;
    let mut label = 0;
    for (i, bank) in centroids.chunks_exact(DIM * K).take(LABELS).enumerate() {
        let d = bank
            .chunks_exact(DIM)
            .map(|p| distance(x, p))
            .min()
            .unwrap_or(u32::MAX);
        if d < first {
            second = first;
            first = d;
            label = i
        } else if d < second {
            second = d
        }
    }
    (label, first, second)
}
pub fn classify(img: &Rgb, params: &[u8; PARAM_BYTES]) -> Prediction {
    let (rect, x) = match describe(img) {
        Ok(x) => x,
        Err(status) => return status,
    };
    let (i, d, rival) = nearest(&x, &params[..WEIGHTS]);
    let p = WEIGHTS + 8 * i;
    let limit = u32::from_le_bytes(core::array::from_fn(|k| params[p + k]));
    let ratio = u32::from_le_bytes(core::array::from_fn(|k| params[p + 4 + k]));
    let label = (i + 1) as u64;
    let lane = protected_lane(label);
    // A dark intrusion can leave the bright box and class unchanged.
    // On a wider lane, verify the entire width at one common belt phase.
    // A box that already overlaps is held by the controller independently.
    if d > limit
        || rival == 0
        || ratio > 100
        || 100 * d >= ratio * rival
        || (lane != TRAVEL_LANE && rect.outside(lane) && !visible_mat(img, lane.0, lane.1))
    {
        return Prediction {
            label: UNKNOWN,
            score: 0,
            rect,
        };
    }
    // Percentage separation of the nearest two classes, not probability.
    let score = (100 - 100 * d / rival) as u64;
    Prediction {
        label,
        score,
        rect,
    }
}
