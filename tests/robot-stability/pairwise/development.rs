//! Separate enrollment, pair learning and angular-gap calibration. This is
//! an isolated host development tool. The predictor has no training metadata.
pub mod match_key;
#[path = "../revision-f/source/user/shared/slide_cdr.rs"]
pub mod slide_cdr;
#[path = "../revision-f/source/user/shared/slide_page.rs"]
pub mod slide_page;
#[path = "../revision-f/source/user/shared/vision_pixels.rs"]
pub mod vision_pixels;
#[path = "../revision-f/source/user/shared/vision_policy.rs"]
pub mod vision_policy;
#[path = "../revision-f/source/kernel/src/desktop/vision_scene.rs"]
pub mod vision_scene;
#[path = "../revision-f/source/user/shared/vision_wire.rs"]
pub mod vision_wire;
use match_key::{Key, Pair, BANK, CLASSES, DIM, HEAD, NODE, POSES, START, TREE, TREES};
use std::{
    fs::{read, OpenOptions},
    io::Write,
};
use vision_policy::{limit, CRAWL};
use vision_wire::{Box2, Rgb, H, PIXELS, W};

const ORIGINAL: &[u8; vision_pixels::PARAM_BYTES] =
    include_bytes!("../revision-f/source/user/shared/vision_model.bin");
fn write(path: &str, d: &[u8]) {
    let mut f = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)
        .unwrap();
    f.write_all(d).unwrap();
    f.sync_all().unwrap();
}
fn meta(a: &[u8]) -> (usize, usize, usize) {
    let word = |i: usize| u16::from_le_bytes([a[i], a[i + 1]]) as usize;
    (word(0), word(2), word(4))
}
fn extent(img: &Rgb) -> Box2 {
    let (mut x0, mut x1, mut y0, mut y1) = (W, 0, H, 0);
    for j in 2..H - 2 {
        for i in 2..W - 2 {
            let p = img[j * W + i];
            if p >> 11 >= 8 || (p >> 5) & 63 >= 16 || p & 31 >= 8 {
                x0 = x0.min(i);
                x1 = x1.max(i);
                y0 = y0.min(j);
                y1 = y1.max(j);
            }
        }
    }
    assert!(x1 > x0 && y1 > y0);
    Box2 {
        x: x0 as u8,
        y: y0 as u8,
        w: (x1 - x0 + 1) as u8,
        h: (y1 - y0 + 1) as u8,
    }
}
fn render(row: &[u8], size: usize, gain: u32, x: usize) -> Rgb {
    let mut im = [0; PIXELS];
    vision_scene::expose(
        &mut im,
        Some(row[6..].try_into().unwrap()),
        x as i32,
        15,
        size,
        gain,
        7 * size,
    );
    im
}
fn fingerprint(row: &[u8], sz: usize, gain: u32) -> Key {
    let im = render(row, sz, gain, 24);
    match_key::describe(&im, extent(&im)).unwrap()
}
fn gap(a: usize, b: usize) -> usize {
    let d = a.abs_diff(b);
    d.min(360 - d)
}
type Catalog = Vec<Vec<(usize, Key)>>;
fn enroll(train: &[u8]) -> Catalog {
    let mut a = vec![Vec::new(); CLASSES];
    let mut seen = std::collections::BTreeSet::new();
    let mut ids = [0; CLASSES];
    assert_eq!(train.len(), CLASSES * POSES * 3206);
    for row in train.chunks_exact(3206) {
        let (label, id, angle) = meta(row);
        assert!(label > 0 && label <= CLASSES && id > 0 && angle < 360 && seen.insert((id, angle)));
        assert!([0, 5, 10, 15, 65, 70, 75, 80, 85].contains(&(angle % 90)));
        let c = label - 1;
        assert!(ids[c] == 0 || ids[c] == id);
        ids[c] = id;
        a[c].push((angle, fingerprint(row, 30, 256)));
    }
    ids.sort();
    assert!(ids.windows(2).all(|v| v[0] != v[1]));
    assert!(a.iter().all(|x| x.len() == POSES));
    a
}
struct Example {
    f: Pair,
    positive: bool,
}
fn pairs(train: &[u8], cat: &Catalog) -> Vec<Example> {
    let mut out = Vec::with_capacity(CLASSES * POSES * 2 * CLASSES);
    for row in train.chunks_exact(3206) {
        let (truth, _, a) = meta(row);
        for (sz, gain, exclude) in [(26, 225, 15), (33, 277, 25)] {
            let v = fingerprint(row, sz, gain);
            for (i, refs) in cat.iter().enumerate() {
                let positive = truth == i + 1;
                let dist = refs
                    .iter()
                    .filter(|(b, _)| !positive || gap(a, *b) >= exclude)
                    .map(|(_, s)| match_key::compare(&v, s))
                    .min_by_key(|z| z.iter().map(|u| usize::from(*u)).sum::<usize>())
                    .unwrap();
                out.push(Example { f: dist, positive });
            }
        }
    }
    assert_eq!(
        out.iter().filter(|r| r.positive).count(),
        CLASSES * POSES * 2
    );
    out
}

struct Stream(u64);
impl Stream {
    fn next(&mut self, bound: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.0 >> 32) as usize) % bound
    }
}
fn loss(n: u64, p: u64) -> u64 {
    (n * p * 1_048_576) / (n + p).max(1)
}
fn tree(rng: &mut Stream, rows: &[Example], idx: &[usize], dst: &mut [u8], node: usize, prior: u8) {
    let p = idx.iter().filter(|i| rows[**i].positive).count() as u64;
    let n = idx.len() as u64 - p;
    let p = 11 * p;
    let pred = if idx.is_empty() {
        prior
    } else {
        (255 * (p + 1) / (n + p + 2)) as u8
    };
    if node >= NODE {
        dst[NODE + node] = pred;
        return;
    }
    let mut best = (loss(n, p), DIM, 0u8);
    if n > 0 && p > 0 {
        let mut cols: [usize; DIM] = std::array::from_fn(|i| i);
        for i in 0..8 {
            let k = i + rng.next(DIM - i);
            cols.swap(i, k);
            let col = cols[i];
            let mut hist = [[0u64; 2]; 256];
            for &id in idx {
                let r = &rows[id];
                hist[r.f[col] as usize][usize::from(r.positive)] += 1;
            }
            let (mut no, mut yes) = (0, 0);
            for (cut, [neg, pos]) in hist.into_iter().enumerate() {
                no += neg;
                yes += pos * 11;
                if neg + pos == 0 || no + yes == p + n {
                    continue;
                }
                let err = loss(no, yes) + loss(n - no, p - yes);
                if err < best.0 {
                    best = (err, col, cut as u8);
                }
            }
        }
    }
    let (left, right): (Vec<usize>, Vec<usize>) = if best.1 == DIM {
        dst[2 * node] = 0;
        dst[2 * node + 1] = 255;
        (Vec::new(), Vec::new())
    } else {
        dst[2 * node] = best.1 as u8;
        dst[2 * node + 1] = best.2;
        idx.iter()
            .copied()
            .partition(|id| rows[*id].f[best.1] <= best.2)
    };
    tree(rng, rows, &left, dst, 2 * node + 1, pred);
    tree(rng, rows, &right, dst, 2 * node + 2, pred);
}
fn fit(rows: &[Example]) -> Vec<u8> {
    assert!(!rows.is_empty());
    let mut rng = Stream(0x7194_8232_d9ab_3107);
    let mut net = vec![0u8; TREES * TREE];
    for dst in net.chunks_exact_mut(TREE) {
        let sample: Vec<_> = (0..rows.len()).map(|_| rng.next(rows.len())).collect();
        tree(&mut rng, rows, &sample, dst, 0, 127);
    }
    net
}

struct Cal {
    cl: usize,
    good: bool,
    top: [u16; 5],
}
fn calibration(raw: &[u8], cat: &Catalog, net: &[u8]) -> Vec<Cal> {
    assert_eq!(raw.len(), 448 * 3206);
    let mut seen = std::collections::BTreeSet::new();
    let mut notes = Vec::new();
    for row in raw.chunks_exact(3206) {
        let (truth, id, a) = meta(row);
        assert!(
            seen.insert((id, a))
                && a < 360
                && [20, 60].contains(&(a % 90))
                && (truth > 0 || id % 2 == 0)
        );
        for i in 0..8 {
            let size = 25 + i;
            let x = if i % 2 == 0 { 4 } else { W - size - 4 };
            let im = render(row, size, 210 + i as u32 * 11, x);
            let p = vision_pixels::classify(&im, ORIGINAL);
            if limit(p).0 != CRAWL {
                continue;
            }
            let good = truth > 0 && p.label as usize == truth;
            let cl = p.label as usize - 1;
            let key = match_key::describe(&im, p.rect).unwrap();
            let mut top = [0; 5];
            for (b, u) in &cat[cl] {
                if good && gap(a, *b) < 25 {
                    continue;
                }
                let score = match_key::vote(&match_key::compare(&key, u), net).unwrap();
                match_key::support(&mut top, score);
            }
            notes.push(Cal { cl, good, top });
        }
    }
    notes
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Candidate {
    k: usize,
    q: usize,
    thresholds: [u16; CLASSES],
    correct: usize,
    lost: usize,
    false_pass: usize,
    eligible: bool,
}
impl Candidate {
    fn rank(&self) -> (usize, usize, usize, usize) {
        (self.false_pass, self.lost, self.k, self.q)
    }
}
fn choose(records: &[Cal]) -> (Vec<Candidate>, Option<Candidate>) {
    let mut survey = Vec::new();
    for k in [1, 3, 5] {
        let total = |v: &Cal| v.top[..k].iter().copied().sum::<u16>();
        for q in 0..=3 {
            let mut r = Candidate {
                k,
                q,
                thresholds: [0; CLASSES],
                correct: 0,
                lost: 0,
                false_pass: 0,
                eligible: true,
            };
            for cl in 0..CLASSES {
                let mut positive: Vec<u16> = records
                    .iter()
                    .filter(|x| x.cl == cl && x.good)
                    .map(total)
                    .collect();
                if positive.is_empty() {
                    r.eligible = false;
                    continue;
                }
                positive.sort_unstable();
                let floor = positive[positive.len() * q / 100].max(1);
                r.thresholds[cl] = floor;
                let missed = positive.iter().filter(|s| **s < floor).count();
                r.eligible &= missed * 100 <= positive.len() * 5;
                r.correct += positive.len() - missed;
                r.lost += missed;
            }
            r.eligible &= r.lost * 100 <= (r.correct + r.lost) * 2;
            r.false_pass = records
                .iter()
                .filter(|x| !x.good && r.thresholds[x.cl] > 0 && total(x) >= r.thresholds[x.cl])
                .count();
            survey.push(r);
        }
    }
    let selected = survey
        .iter()
        .filter(|v| v.eligible)
        .min_by_key(|v| v.rank())
        .cloned();
    (survey, selected)
}
fn main() {
    let argv: Vec<_> = std::env::args().collect();
    assert_eq!(argv.len(), 5);
    let train = read(&argv[1]).unwrap();
    let cat = enroll(&train);
    let examples = pairs(&train, &cat);
    let net = fit(&examples);
    let rows = calibration(&read(&argv[2]).unwrap(), &cat, &net);
    let (survey, selected) = choose(&rows);
    let mut audit = Vec::new();
    for row in &rows {
        writeln!(audit, "[\"obs\",{},{},{:?}]", row.cl, row.good, row.top).unwrap();
    }
    for c in &survey {
        writeln!(
            audit,
            "[\"config\",{},{},{:?},{},{},{},{},{}]",
            c.k,
            c.q,
            c.thresholds,
            c.correct,
            c.lost,
            c.false_pass,
            c.eligible,
            selected.as_ref() == Some(c)
        )
        .unwrap();
    }
    write(&argv[4], &audit);
    let Some(c) = selected else {
        eprintln!("no eligible development configuration");
        std::process::exit(3)
    };
    let mut bank = vec![0; BANK];
    bank[..6].copy_from_slice(b"PAIR01");
    bank[6] = c.k as u8;
    bank[7] = c.q as u8;
    for (idx, t) in c.thresholds.iter().enumerate() {
        bank[8 + 2 * idx..10 + 2 * idx].copy_from_slice(&t.to_le_bytes());
    }
    bank[HEAD..START].copy_from_slice(&net);
    for (key, (_, v)) in bank[START..]
        .chunks_exact_mut(match_key::KEY)
        .zip(cat.iter().flatten())
    {
        key.copy_from_slice(v);
    }
    write(&argv[3], &bank);
    println!("paired development fit poses={} comparisons={} proposals={} configurations={} k={} q={} retained={} misses={} impostors={} bytes={}",train.len()/3206,examples.len(),rows.len(),survey.len(),c.k,c.q,c.correct,c.lost,c.false_pass,bank.len());
}
#[cfg(test)]
mod pair_tests {
    use super::*;
    use crate::vision_wire::{Prediction, UNKNOWN};
    #[test]
    fn symmetric_bounded_distances() {
        let a = [0u8; 512];
        let mut b = a;
        b[0..32].fill(255);
        b[256..264].fill(127);
        b[510] = 41;
        b[511] = 87;
        let mut want = [0; DIM];
        want[0] = 128;
        want[4] = 64;
        want[17] = 64;
        want[18] = 128;
        want[22] = 41;
        want[23] = 87;
        assert_eq!(match_key::compare(&a, &b), want);
        assert_eq!(match_key::compare(&b, &a), want);
        assert_eq!(match_key::compare(&b, &b), [0; DIM]);
        assert_eq!(match_key::compare(&a, &[255; 512]), [255; DIM]);
        let image = [u16::MAX; PIXELS];
        let rect = Box2 {
            x: 4,
            y: 15,
            w: 25,
            h: 25,
        };
        let one = match_key::describe(&image, rect).unwrap();
        assert_eq!(
            match_key::compare(&one, &match_key::describe(&image, rect).unwrap()),
            [0; DIM]
        );
    }
    #[test]
    fn veto_only_for_valid_sides() {
        let im = [0; PIXELS];
        let rect = Box2 {
            x: 4,
            y: 15,
            w: 24,
            h: 25,
        };
        let part = Prediction {
            label: 1,
            score: 98,
            rect,
        };
        let black = vec![0u8; BANK];
        let nil: &[u8; BANK] = black.as_slice().try_into().unwrap();
        let hold = match_key::check(&im, part, nil);
        assert_eq!(limit(part).0, CRAWL);
        assert_eq!(
            hold,
            Prediction {
                label: UNKNOWN,
                score: 0,
                rect
            }
        );
        assert_eq!(limit(hold).0, 0);
        for p in [
            Prediction::blind(),
            Prediction {
                label: 0,
                score: 100,
                ..Default::default()
            },
            hold,
            Prediction {
                label: u64::MAX,
                ..part
            },
            Prediction {
                rect: Box2 { x: 36, ..rect },
                ..part
            },
            Prediction { score: 0, ..part },
            Prediction { label: 0, ..part },
        ] {
            assert_ne!(limit(p).0, CRAWL);
            assert_eq!(match_key::check(&im, p, nil), p);
        }
    }
    #[test]
    fn angular_gap_and_integer_votes() {
        assert_eq!(gap(355, 5), 10);
        assert_eq!(gap(10, 345), 25);
        assert_eq!(gap(180, 0), 180);
        let mut net = vec![0; TREES * TREE];
        for t in net.chunks_exact_mut(TREE) {
            t[1] = 9;
            t[2 * NODE..2 * NODE + 8].fill(7);
            t[2 * NODE + 8..].fill(255);
        }
        assert_eq!(match_key::vote(&[9; DIM], &net), Some(48 * 7));
        assert_eq!(match_key::vote(&[10; DIM], &net), Some(48 * 255));
        assert_eq!(match_key::vote(&[0; DIM], &net[..net.len() - 1]), None);
        net[0] = DIM as u8;
        assert_eq!(match_key::vote(&[0; DIM], &net), None);
        let mut rank = [0; 5];
        for z in [2, 15, 7, 15, 4, 18, 4, 5] {
            match_key::support(&mut rank, z);
        }
        assert_eq!(rank, [18, 15, 15, 7, 5]);
    }
    #[test]
    fn select_uses_only_eligible_thresholds() {
        let mut examples = Vec::new();
        for cl in 0..CLASSES {
            for i in 0..100 {
                examples.push(Cal {
                    cl,
                    good: true,
                    top: [101 + i; 5],
                });
            }
            examples.push(Cal {
                cl,
                good: false,
                top: [102; 5],
            });
        }
        let (table, best) = choose(&examples);
        assert_eq!(table.len(), 12);
        let best = best.unwrap();
        assert_eq!(best.rank(), (0, 24, 1, 2));
        assert_eq!(best.thresholds, [103; 12]);
        assert!(!table[3].eligible);
        examples.retain(|x| x.cl != 0);
        assert!(choose(&examples).1.is_none());
    }
}
