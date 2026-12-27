//! Extra appearance measurements for side candidates only.
//! No clock, command, photo catalog or other temporal input.
use super::vision_wire::{Box2, Prediction, Rgb, H, UNKNOWN, W};
pub type Key = [u8; 256];
pub const POSES: usize = 72;
pub const CLASSES: usize = 12;
pub const ROW: usize = POSES * 256 + 5 * 4;
pub const BANK: usize = 1 + CLASSES * ROW;
pub fn rgb(px: u16) -> [u32; 3] {
    [
        (px >> 11) as u32 * 2,
        (px >> 5 & 63) as u32,
        (px & 31) as u32 * 2,
    ]
}
pub fn lit(px: u16) -> bool {
    px >> 11 >= 8 || (px >> 5 & 63) >= 16 || (px & 31) >= 8
}
fn share(n: u32, d: u32) -> u8 {
    ((255 * n + d / 2) / d.max(1)).min(255) as u8
}
fn root(x: u32) -> u8 {
    let mut y = 0u32;
    for bit in (0..8).rev() {
        let z = y | (1 << bit);
        if z * z <= x {
            y = z
        }
    }
    y as u8
}
pub fn fingerprint(pixels: &Rgb, b: Box2) -> Option<Key> {
    if !b.valid() {
        return None;
    }
    let (x, y, w, h) = (b.x as usize, b.y as usize, b.w as usize, b.h as usize);
    if x + w > W - 2 || y + h > H - 2 {
        return None;
    }
    let mut out = [0u8; 256];
    let mut color = [0u32; 64];
    let mut count = 0u32;
    let mut energy = 0u32;
    let mut bins = [[0u16; 64]; 4];
    let mut shape = [0u32; 60];
    let mut area = [0u32; 60];
    let mut cell = [[0u32; 5]; 16];
    for j in 0..h {
        for i in 0..w {
            let mask = [j * 6 / h * 6 + i * 6 / w, 36 + i * 12 / w, 48 + j * 12 / h];
            for k in mask {
                area[k] += 1
            }
            let z = &mut cell[j * 4 / h * 4 + i * 4 / w];
            z[4] += 1;
            let px = pixels[(y + j) * W + x + i];
            if !lit(px) {
                continue;
            }
            count += 1;
            for k in mask {
                shape[k] += 1
            }
            let [r, g, b] = rgb(px);
            let mx = r.max(g).max(b);
            let gap = mx - r.min(g).min(b);
            let sum = r + g + b;
            energy += mx;
            let sat = gap * 63 / mx;
            color[48 + (sat / 4) as usize] += 1;
            // Triangular interpolation along a circular hue axis.
            if gap > 0 {
                let (sector, a, c) = if r == mx {
                    (0, g, b)
                } else if g == mx {
                    (2, b, r)
                } else {
                    (4, r, g)
                };
                let u = ((sector + 6) * gap + a - c) * 8;
                let first = (u / gap) % 48;
                let second = (first + 1) % 48;
                let frac = sat * (u % gap) / gap;
                color[first as usize] += sat - frac;
                color[second as usize] += frac;
            }
            for (channel, v) in [r, g, b].into_iter().enumerate() {
                let part = (v * 63 + sum / 2) / sum;
                bins[channel][part as usize] += 1;
                z[channel] += part;
            }
            z[3] += 1;
        }
    }
    if count == 0 || energy == 0 {
        return None;
    }
    for j in 0..h {
        for &px in &pixels[(y + j) * W + x..(y + j) * W + x + w] {
            if !lit(px) {
                continue;
            }
            let [r, g, b] = rgb(px);
            let light = ((r.max(g).max(b) * count * 32 + energy / 2) / energy).min(63);
            bins[3][light as usize] += 1;
        }
    }
    for (k, &n) in color.iter().enumerate() {
        let den = if k < 48 { count * 63 } else { count };
        out[k] = root((u64::from(n) * 65025 / u64::from(den)) as u32)
    }
    for (ch, arr) in bins.iter().enumerate() {
        let mut before = 0u32;
        let mut k = 0;
        for (v, &m) in arr.iter().enumerate() {
            before += u32::from(m);
            while k < 16 && (k as u32 * 2 + 1) * count <= before * 32 {
                out[64 + ch * 16 + k] = (4 * v) as u8;
                k += 1
            }
        }
    }
    for k in 0..60 {
        out[128 + k] = share(shape[k], area[k])
    }
    out[188] = share(w as u32, (w + h) as u32);
    out[189] = share(count, (w * h) as u32);
    out[190] = out[188];
    out[191] = out[189];
    for (i, c) in cell.iter().enumerate() {
        for j in 0..3 {
            out[192 + 4 * i + j] = share(c[j], 63 * c[3])
        }
        out[195 + 4 * i] = share(c[3], c[4]);
    }
    Some(out)
}
pub fn errors(p: &Key, reference: &[u8]) -> [u32; 4] {
    assert_eq!(reference.len(), 256);
    let mut loss = [0u32; 4];
    for i in 0..256 {
        loss[i / 64] += u32::from(p[i].abs_diff(reference[i]))
    }
    loss
}
pub fn minima(p: &Key, bank: &[u8]) -> [u32; 4] {
    assert_eq!(bank.len(), POSES * 256);
    let mut res = [u32::MAX; 4];
    for reference in bank.chunks_exact(256) {
        let ds = errors(p, reference);
        for k in 0..4 {
            res[k] = res[k].min(ds[k])
        }
    }
    res
}
pub fn measures(p: &Key, bank: &[u8], scale: [u32; 4]) -> [u32; 3] {
    assert_eq!(bank.len(), POSES * 256);
    let mut lowest = [u32::MAX; 4];
    let mut together = u32::MAX;
    for reference in bank.chunks_exact(256) {
        let ds = errors(p, reference);
        let mut t = 0;
        for k in 0..4 {
            let ratio = ds[k] * 1024 / scale[k].max(1);
            lowest[k] = lowest[k].min(ratio);
            t += ratio;
        }
        together = together.min(t);
    }
    [together, *lowest.iter().max().unwrap(), lowest.iter().sum()]
}
pub fn check(img: &Rgb, p: Prediction, model: &[u8; BANK]) -> Prediction {
    use super::vision_policy::{limit, CRAWL};
    if limit(p).0 != CRAWL {
        return p;
    }
    let reject = Prediction {
        label: UNKNOWN,
        score: 0,
        rect: p.rect,
    };
    let Some(key) = fingerprint(img, p.rect) else {
        return reject;
    };
    let method = usize::from(model[0]);
    let at = 1 + (p.label as usize - 1) * ROW;
    let row = &model[at..at + ROW];
    let read = |k: usize| u32::from_le_bytes(row[k * 4..k * 4 + 4].try_into().unwrap());
    let scale = core::array::from_fn(read);
    if method > 2
        || scale.into_iter().any(|v| v == 0 || v > 64 * 255)
        || read(4) > 4 * 64 * 255 * 1024
    {
        return reject;
    }
    if measures(&key, &row[20..], scale)[method] <= read(4) {
        p
    } else {
        reject
    }
}
