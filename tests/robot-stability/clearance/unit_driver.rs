//! Fit the secondary development-only permit check. No test input argument.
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
use match_key::{fingerprint, measures, minima, Key, BANK, CLASSES, POSES, ROW};
use std::fs::{read, OpenOptions};
use std::io::Write;
use vision_pixels::*;
use vision_policy::{limit, CRAWL};
use vision_wire::*;

const ORIGINAL: &[u8; PARAM_BYTES] =
    include_bytes!("../revision-f/source/user/shared/vision_model.bin");
fn create(path: &str, v: &[u8]) {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .unwrap()
        .write_all(v)
        .unwrap()
}
fn word(x: &[u8]) -> usize {
    u16::from_le_bytes([x[0], x[1]]) as usize
}

fn pick(mut values: Vec<u32>, q: usize) -> u32 {
    assert!(!values.is_empty() && (1..=1000).contains(&q));
    values.sort_unstable();
    values[(values.len() * q + 999) / 1000 - 1]
}

fn positive_box(img: &Rgb) -> Box2 {
    let (mut least_x, mut least_y, mut xmax, mut ymax) = (W, H, 0, 0);
    for y in 2..H - 2 {
        for x in 2..W - 2 {
            if match_key::lit(img[y * W + x]) {
                least_x = least_x.min(x);
                xmax = xmax.max(x);
                least_y = least_y.min(y);
                ymax = ymax.max(y);
            }
        }
    }
    assert!(xmax > least_x && ymax > least_y);
    let b = Box2 {
        x: least_x as u8,
        y: least_y as u8,
        w: (1 + xmax - least_x) as u8,
        h: (1 + ymax - least_y) as u8,
    };
    assert!(b.valid());
    b
}
fn gather(raw: &[u8]) -> Vec<Vec<u8>> {
    let mut blocks = vec![Vec::new(); CLASSES];
    let mut keys = std::collections::HashSet::new();
    for item in raw.chunks_exact(3206) {
        let (label, id, angle) = (word(item), word(&item[2..]), word(&item[4..]));
        assert!((1..=CLASSES).contains(&label) && keys.insert((id, angle)));
        assert!([0, 5, 10, 15, 65, 70, 75, 80, 85].contains(&(angle % 90)));
        for size in [40, 28] {
            let mut im = [0; PIXELS];
            vision_scene::expose(
                &mut im,
                Some(item[6..].try_into().unwrap()),
                28,
                12,
                size,
                256,
                0,
            );
            let b = positive_box(&im);
            let key = fingerprint(&im, b).unwrap();
            blocks[label - 1].extend_from_slice(&key);
        }
    }
    assert!(blocks.iter().all(|v| v.len() == POSES * 256));
    blocks
}
struct Sample {
    class: usize,
    matched: bool,
    key: Key,
}
fn develop(raw: &[u8]) -> Vec<Sample> {
    let mut set = Vec::new();
    let mut unique = std::collections::HashSet::new();
    for row in raw.chunks_exact(3206) {
        let (label, id, angle) = (word(row), word(&row[2..]), word(&row[4..]));
        assert!(label > 0 || id % 2 == 0);
        assert!([20, 60].contains(&(angle % 90)) && unique.insert((id, angle)));
        for k in 0..8 {
            let size = 25 + k % 6;
            let gain = 211 + 11 * k as u32;
            for x in [4, W - size - 4] {
                let mut im = [0u16; PIXELS];
                vision_scene::expose(
                    &mut im,
                    Some(row[6..].try_into().unwrap()),
                    x as i32,
                    14 + (k % 7) as i32,
                    size,
                    gain,
                    5 * k,
                );
                let p = classify(&im, ORIGINAL);
                if limit(p).0 == CRAWL {
                    assert_eq!(positive_box(&im), p.rect);
                    set.push(Sample {
                        class: p.label as usize - 1,
                        matched: label == p.label as usize,
                        key: fingerprint(&im, p.rect).unwrap(),
                    });
                }
            }
        }
    }
    assert_eq!(unique.len(), 56 * 8);
    set
}

fn main() {
    let a: Vec<_> = std::env::args().collect();
    assert_eq!(a.len(), 5);
    let raw = read(&a[1]).unwrap();
    let other = read(&a[2]).unwrap();
    assert_eq!((raw.len(), other.len()), (432 * 3206, 448 * 3206));
    let bank = gather(&raw);
    let set = develop(&other);
    let mut scales = Vec::new();
    let mut positives = [0usize; CLASSES];
    for c in 0..CLASSES {
        let all: Vec<_> = set
            .iter()
            .filter(|s| s.matched && s.class == c)
            .map(|s| minima(&s.key, &bank[c]))
            .collect();
        positives[c] = all.len();
        assert!(!all.is_empty());
        scales.push(core::array::from_fn(|i| {
            pick(all.iter().map(|row| row[i]).collect(), 750).max(1)
        }));
    }
    let samples: Vec<_> = set
        .iter()
        .map(|s| measures(&s.key, &bank[s.class], scales[s.class]))
        .collect();
    let total = positives.iter().sum::<usize>();
    let mut all = Vec::new();
    let mut log=String::from("rule,quantile,eligible_known,retained_known,wrong_candidates,wrong_admitted,meets,per_class_known,thresholds\n");
    for choice in 0..3 {
        for q in [980usize, 990, 995, 1000, 1050, 1100, 1250, 1500] {
            let mut radii = [0; CLASSES];
            for c in 0..CLASSES {
                let values = set
                    .iter()
                    .zip(&samples)
                    .filter(|(s, _)| s.matched && s.class == c)
                    .map(|(_, d)| d[choice])
                    .collect();
                let t = pick(values, q.min(1000));
                radii[c] = ((u64::from(t) * q.max(1000) as u64 + 999) / 1000) as u32;
            }
            let mut retained = [0usize; CLASSES];
            let mut bad = 0;
            for (s, val) in set.iter().zip(&samples) {
                if val[choice] <= radii[s.class] {
                    if s.matched {
                        retained[s.class] += 1
                    } else {
                        bad += 1;
                    }
                }
            }
            let good = retained.iter().sum::<usize>();
            let ok = good * 100 >= total * 98
                && (0..CLASSES).all(|k| retained[k] * 10 >= positives[k] * 9);
            if ok {
                all.push((bad, total - good, choice, q, radii));
            }
            log.push_str(&format!(
                "{choice},{q},{total},{good},{},{bad},{ok},\"{retained:?}\",\"{radii:?}\"\n",
                set.len() - total
            ));
        }
    }
    create(&a[4], log.as_bytes());
    assert!(!all.is_empty());
    all.sort_unstable();
    let (bad, missed, method, q, limit) = all[0];
    let mut output = vec![method as u8];
    for c in 0..CLASSES {
        for n in scales[c].into_iter().chain([limit[c]]) {
            output.extend_from_slice(&n.to_le_bytes())
        }
        output.extend_from_slice(&bank[c]);
    }
    assert_eq!(output.len(), 1 + CLASSES * ROW);
    let _bound: &[u8; BANK] = output.as_slice().try_into().unwrap();
    create(&a[3], &output);
    println!("Fit rule {method}, q {q}, {total} eligible known ({positives:?}), {missed} withheld, {bad}/{} false positives left. Bytes {}.",set.len()-total,output.len());
}

#[cfg(test)]
mod test {
    use super::*;
    #[test]
    fn integer_feature_extremes() {
        let b = Box2 {
            x: 2,
            y: 2,
            w: 92,
            h: 60,
        };
        let mut frame = [0; PIXELS];
        assert!(fingerprint(&frame, b).is_none());
        for fill in [0xffff, 0xf800, 0x07e0, 0x001f, 0x8888, 0x0450, 0x1049] {
            frame.fill(fill);
            let p = fingerprint(&frame, b).unwrap();
            assert_eq!(p[189], 255);
            assert_eq!(match_key::errors(&p, &p), [0; 4]);
            let bank = p.repeat(POSES);
            assert_eq!(measures(&p, &bank, [1; 4]), [0; 3]);
        }
        assert_eq!(match_key::errors(&[0; 256], &[255; 256]), [16320; 4]);
        assert_eq!(
            measures(&[0; 256], &vec![255; 256 * POSES], [1; 4]),
            [66846720, 16711680, 66846720]
        );
    }
    #[test]
    fn preserves_occupied_center_clear_rejection_and_fails_on_invalid_bank() {
        let bytes = vec![0u8; BANK];
        let bad: &[u8; BANK] = bytes.as_slice().try_into().unwrap();
        let mut img = [0; PIXELS];
        let p = Prediction {
            label: 4,
            rect: Box2 {
                x: 4,
                y: 12,
                w: 20,
                h: 20,
            },
            score: 30,
        };
        assert_eq!(limit(p).0, 48);
        img.fill(0xffff);
        assert_eq!(limit(match_key::check(&img, p, bad)).0, 0);
        let mut center = p;
        center.rect.x = 40;
        assert_eq!(match_key::check(&img, center, bad), center);
        for q in [
            Prediction::blind(),
            Prediction {
                label: UNKNOWN,
                ..Default::default()
            },
            Prediction {
                label: 0,
                score: 100,
                ..Default::default()
            },
        ] {
            assert_eq!(match_key::check(&img, q, bad), q);
        }
        assert!(fingerprint(&img, Box2::default()).is_none());
    }
    #[test]
    fn percentile_uses_integer_nearest_rank() {
        assert_eq!(pick(vec![1, 9, 2, 4], 750), 4);
        assert_eq!(pick((1..=200).rev().collect(), 995), 199);
        assert_eq!(pick((1..=100).collect(), 1000), 100);
    }
}
