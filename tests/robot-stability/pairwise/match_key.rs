//! Integer verification of a side suggestion. The only permitted change is
//! an additional veto. The probe gets an RGB565 crop and a frozen bank.
use crate::vision_policy::{limit, CRAWL};
use crate::vision_wire::{Box2, Prediction, Rgb, UNKNOWN, W};
pub const CLASSES: usize = 12;
pub const POSES: usize = 36;
pub const KEY: usize = 512;
pub const DIM: usize = 24;
pub type Key = [u8; KEY];
pub type Pair = [u8; DIM];
pub const TREES: usize = 48;
pub const NODE: usize = 15;
pub const TREE: usize = 2 * NODE + 16;
pub const HEAD: usize = 32;
pub const START: usize = HEAD + TREES * TREE;
pub const BANK: usize = START + CLASSES * POSES * KEY;

fn color(p: u16) -> Option<[usize; 3]> {
    let r = usize::from(p >> 11) * 2;
    let g = usize::from((p >> 5) & 63);
    let b = usize::from(p & 31) * 2;
    (r.max(g).max(b) >= 16).then_some([r, g, b])
}
fn mean(sum: usize, n: usize) -> u8 {
    ((sum + n / 2) / n.max(1)).min(255) as u8
}
fn grad(a: usize, b: usize) -> usize {
    a.abs_diff(b)
}
pub fn describe(image: &Rgb, rect: Box2) -> Option<Key> {
    if !rect.valid() {
        return None;
    }
    let (x, y, w, h) = (
        rect.x as usize,
        rect.y as usize,
        rect.w as usize,
        rect.h as usize,
    );
    let mut sum = 0;
    let mut n = 0;
    for j in 0..h {
        for i in 0..w {
            if let Some([r, g, b]) = color(image[(y + j) * W + x + i]) {
                n += 1;
                sum += r.max(g).max(b);
            }
        }
    }
    if n < 36 {
        return None;
    }
    let bright = |p| color(p).map_or(0, |[r, g, b]| (r.max(g).max(b) * n * 160 / sum).min(255));
    let mut cells = [[0usize; 5]; 64];
    let mut hist = [[0u16; 64]; 8];
    let mut joint = [0usize; 64];
    let mut edges = [0usize; 32];
    let mut profile = [0usize; 32];
    let mut denom = [0usize; 32];
    let mut perimeter = 0;
    for j in 0..h {
        for i in 0..w {
            let k = (y + j) * W + x + i;
            let cell = &mut cells[(j * 8 / h) * 8 + i * 8 / w];
            let col = i * 15 / w;
            let row = 15 + j * 15 / h;
            cell[0] += 1;
            denom[col] += 1;
            denom[row] += 1;
            let Some([r, g, b]) = color(image[k]) else {
                continue;
            };
            profile[col] += 1;
            profile[row] += 1;
            let total = r + g + b;
            let red = r * 255 / total;
            let blue = b * 255 / total;
            let green = g * 255 / total;
            let max = r.max(g).max(b);
            let min = r.min(g).min(b);
            let saturation = 255 * (max - min) / max;
            let value = bright(image[k]);
            let contrast = |p| grad(value, bright(p));
            let dx = if i > 0 { contrast(image[k - 1]) } else { value };
            let dy = if j > 0 { contrast(image[k - W]) } else { value };
            if i == 0 || color(image[k - 1]).is_none() {
                perimeter += 1;
            }
            if i + 1 == w || color(image[k + 1]).is_none() {
                perimeter += 1;
            }
            if j == 0 || color(image[k - W]).is_none() {
                perimeter += 1;
            }
            if j + 1 == h || color(image[k + W]).is_none() {
                perimeter += 1;
            }
            cell[1] += 1;
            cell[2] += red;
            cell[3] += blue;
            cell[4] += value;
            joint[(red / 32) * 8 + blue / 32] += 1;
            edges[dx / 16] += 1;
            edges[16 + dy / 16] += 1;
            for (a, q) in [red, green, blue, saturation, value, dx, dy, (dx + dy) / 2]
                .into_iter()
                .enumerate()
            {
                hist[a][q / 4] += 1;
            }
        }
    }
    let mut key = [0; KEY];
    for (c, [all, num, red, blue, light]) in cells.into_iter().enumerate() {
        key[c] = mean(num * 255, all);
        key[64 + c] = mean(red, num);
        key[128 + c] = mean(blue, num);
        key[192 + c] = mean(light, num);
    }
    for (a, freq) in hist.iter().enumerate() {
        let (mut i, mut acc) = (0, freq[0] as usize);
        for bin in 0..16 {
            let rank = (2 * bin + 1) * n / 32;
            while i < 63 && acc <= rank {
                i += 1;
                acc += freq[i] as usize;
            }
            key[256 + a * 16 + bin] = (i * 4) as u8;
        }
    }
    for i in 0..64 {
        key[384 + i] = mean(255 * joint[i], n);
    }
    for i in 0..32 {
        key[448 + i] = mean(255 * edges[i], n);
        key[480 + i] = mean(255 * profile[i], denom[i]);
    }
    key[510] = mean(255 * w, w + h);
    key[511] = mean(64 * perimeter, 2 * (w + h));
    Some(key)
}

pub fn compare(a: &Key, b: &Key) -> Pair {
    let mut f = [0; DIM];
    for (z, (first, k)) in [
        (0, 64),
        (64, 64),
        (128, 64),
        (192, 64),
        (256, 16),
        (272, 16),
        (288, 16),
        (304, 16),
        (320, 16),
        (336, 16),
        (352, 16),
        (368, 16),
        (384, 64),
        (448, 16),
        (464, 16),
        (480, 15),
        (495, 15),
        (510, 2),
    ]
    .into_iter()
    .enumerate()
    {
        let mut l1 = 0;
        let mut sq = 0;
        for i in first..first + k {
            let d = usize::from(a[i].abs_diff(b[i]));
            l1 += d;
            sq += d * d;
        }
        f[z] = mean(l1, k);
        if z < 4 {
            f[18 + z] = mean(sq, 255 * k);
        }
    }
    f[22] = a[510].abs_diff(b[510]);
    f[23] = a[511].abs_diff(b[511]);
    f
}
pub fn vote(pair: &Pair, model: &[u8]) -> Option<u16> {
    if model.len() != TREE * TREES {
        return None;
    }
    let mut sum = 0;
    for tree in model.chunks_exact(TREE) {
        let mut node = 0;
        for _ in 0..4 {
            let col = tree[2 * node] as usize;
            let pivot = tree[2 * node + 1];
            node = 2 * node + 1 + usize::from(*pair.get(col)? > pivot);
        }
        sum += u16::from(tree[NODE + node]);
    }
    Some(sum)
}
pub fn support(rank: &mut [u16; 5], score: u16) {
    let mut carry = score;
    for v in rank {
        if carry > *v {
            core::mem::swap(v, &mut carry);
        }
    }
}
pub fn score(view: &Key, label: usize, bank: &[u8; BANK]) -> Option<u16> {
    if !(1..=CLASSES).contains(&label) || &bank[..6] != b"PAIR01" || !matches!(bank[6], 1 | 3 | 5) {
        return None;
    }
    let offset = START + (label - 1) * POSES * KEY;
    let mut best = [0; 5];
    for row in bank[offset..offset + POSES * KEY].chunks_exact(KEY) {
        support(
            &mut best,
            vote(&compare(view, row.try_into().ok()?), &bank[HEAD..START])?,
        );
    }
    Some(best[..bank[6] as usize].iter().sum())
}
pub fn check(image: &Rgb, p: Prediction, bank: &[u8; BANK]) -> Prediction {
    if limit(p).0 != CRAWL {
        return p;
    }
    let label = p.label as usize;
    let min = 6 + label * 2;
    let cutoff = u16::from_le_bytes([bank[min], bank[min + 1]]);
    if cutoff > 0
        && describe(image, p.rect)
            .and_then(|f| score(&f, label, bank))
            .is_some_and(|s| s >= cutoff)
    {
        p
    } else {
        Prediction {
            label: UNKNOWN,
            score: 0,
            rect: p.rect,
        }
    }
}
