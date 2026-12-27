//! Reproducible offline learner and blind scorer. Only fit reads train and
//! calibration. Only score reads test. Images and angles never enter weights.
#[path = "../source/user/shared/slide_page.rs"]
pub mod slide_page;
#[path = "../source/user/shared/vision_pixels.rs"]
pub mod vision_pixels;
#[path = "../source/kernel/src/desktop/vision_scene.rs"]
pub mod vision_scene;
#[path = "../source/user/shared/vision_wire.rs"]
pub mod vision_wire;
use std::fs::{read, OpenOptions};
use std::io::Write;
use vision_pixels::*;
use vision_wire::*;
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
fn cover(dataset: &str, rounds: usize, mut f: impl FnMut(usize, usize, usize, usize, &Rgb)) {
    let all = read(dataset).unwrap();
    assert_eq!(all.len() % 3206, 0);
    for row in all.chunks_exact(3206) {
        let (label, id, angle) = (word(row), word(&row[2..]), word(&row[4..]));
        let view: &[u8; 3200] = row[6..].try_into().unwrap();
        let mut img = [0; PIXELS];
        // Same transformation schedule for ALL objects. No ID-dependent location.
        for j in 0..rounds {
            let size = if j == 0 {
                40
            } else {
                26 + (j * 13 + angle * 7) % 21
            };
            let x = if j == 0 {
                28
            } else {
                5 + (j * 17 + angle * 3) % (W - size - 9)
            };
            let y = if j == 0 {
                12
            } else {
                5 + (j * 19 + angle * 11) % (H - size - 9)
            };
            let gain = if j == 0 {
                256
            } else {
                208 + (angle * 11 + j * 29) % 100
            };
            vision_scene::expose(
                &mut img,
                Some(view),
                x as i32,
                y as i32,
                size,
                gain as u32,
                j * 3,
            );
            f(label, id, angle, j, &img);
        }
    }
}
fn fit(bank: &[Descriptor]) -> Vec<Descriptor> {
    // Farthest-point seeding plus deterministic Lloyd iterations.
    let mut c = vec![bank[0]];
    while c.len() < K {
        let best = bank
            .iter()
            .max_by_key(|v| c.iter().map(|t| distance(t, &v[..])).min().unwrap())
            .unwrap();
        c.push(*best);
    }
    for _ in 0..25 {
        let mut bins = vec![[0u32; DIM]; K];
        let mut counts = [0u32; K];
        for v in bank {
            let i = (0..K).min_by_key(|&i| distance(v, &c[i])).unwrap();
            counts[i] += 1;
            for (a, b) in bins[i].iter_mut().zip(v) {
                *a += *b as u32
            }
        }
        let was = c.clone();
        for i in 0..K {
            let n = counts[i];
            if n != 0 {
                c[i] = core::array::from_fn(|k| ((bins[i][k] + n / 2) / n) as u8)
            }
        }
        if c == was {
            break;
        }
    }
    c
}
fn train(train: &str, dev: &str, out: &str) {
    let mut features = vec![Vec::new(); LABELS];
    let mut poses = vec![Vec::new(); LABELS];
    cover(train, 12, |label, _, a, _, img| {
        assert!([0, 5, 10, 15, 65, 70, 75, 80, 85].contains(&(a % 90)) && label != 0);
        if let Ok((_, f)) = describe(img) {
            features[label - 1].push(f);
            poses[label - 1].push(a)
        }
    });
    let mut p = Vec::new();
    for bank in &features {
        assert!(bank.len() > 330);
        for center in fit(bank) {
            p.extend(center)
        }
    }
    assert_eq!(p.len(), WEIGHTS);
    let mut scores = vec![Vec::new(); LABELS];
    let mut ng = 0;
    cover(dev, 9, |label, id, a, _, img| {
        assert!([20, 60].contains(&(a % 90)) && (label != 0 || id % 2 == 0));
        if let Ok((_, f)) = describe(img) {
            let (i, d, s) = nearest(&f, &p);
            scores[i].push((label, d, s));
        } else {
            ng += 1
        }
    });
    println!("calibration localizer declines {ng}");
    // Jackknife the training sectors. Reserve the adjacent views together.
    // Estimate distance to the closest view at least 25 degrees away, a
    // pessimistic proxy for a held-out sector. Never fit to the test images.
    for i in 0..LABELS {
        for (j, x) in features[i].iter().enumerate().step_by(3) {
            let (a, _) = (poses[i][j], j);
            let far = features[i]
                .iter()
                .enumerate()
                .filter_map(|(m, z)| {
                    let angle = poses[i][m].abs_diff(a);
                    (angle.min(360 - angle) >= 25).then(|| distance(x, z))
                })
                .min()
                .unwrap();
            let rival = p
                .chunks_exact(DIM * K)
                .enumerate()
                .filter(|(m, _)| *m != i)
                .flat_map(|(_, bank)| bank.chunks_exact(DIM))
                .map(|w| distance(x, w))
                .min()
                .unwrap();
            scores[i].push((i + 1, far, rival));
        }
    }
    // Calibrate a radius for each known object. Do not optimize on test.
    // A false acceptance costs at least eight rejections, and the competitor
    // must be at least one quarter farther away even when the radius passes.
    for (i, rows) in scores.iter().enumerate() {
        let mut best = (i32::MIN, 0, 0, 0, 0);
        for lim in (4000u32..=380_000).step_by(2000) {
            for ratio in (22..=80u32).step_by(2) {
                let mut hit = 0;
                let mut wrong = 0;
                for &(label, d, s) in rows {
                    if d <= lim && 100 * d < ratio * s {
                        if label == i + 1 {
                            hit += 1
                        } else {
                            wrong += 1
                        }
                    }
                }
                let utility = hit * 20 - wrong * 120 - (lim / 10000) as i32 - (ratio / 15) as i32;
                if utility > best.0 {
                    best = (utility, lim, ratio, hit, wrong)
                }
            }
        }
        let (_, limit, ratio, hit, wrong) = best;
        // Small generalization allowance for a nearby unobserved view, still
        // constrained by the independent class-margin rule.
        let radius = (limit * 6 / 5).max(48_000);
        let margin = (ratio + 8).clamp(45, 80);
        println!("class {:2} {:12} radius {radius:6} ratio {margin:2} development + jackknife positive {hit} wrong {wrong}",i+1,NAMES[i+1]);
        p.extend(radius.to_le_bytes());
        p.extend(margin.to_le_bytes());
    }
    assert_eq!(p.len(), PARAM_BYTES);
    create(out, &p)
}
fn score(weights: &str, test: &str, out: &str) {
    let p: [u8; PARAM_BYTES] = read(weights).unwrap().try_into().unwrap();
    let mut totals = [[0u32; 5]; 13];
    let mut cm =
        String::from("object,pose,transform,truth,prediction,margin,x,y,width,height,checksum\n");
    cover(test, 11, |label, id, a, j, img| {
        assert!([30, 35, 40, 45, 50].contains(&(a % 90)) && (label != 0 || id % 2 == 1));
        let d = classify(img, &p);
        assert!(d.valid());
        let pred = d.label as usize;
        let b = &mut totals[label];
        b[0] += 1;
        if pred > LABELS {
            b[1] += 1
        } else if pred == 0 {
            b[2] += 1
        } else if pred == label {
            b[3] += 1
        } else {
            b[4] += 1
        }
        let r = d.rect;
        cm.push_str(&format!(
            "{id},{a},{j},{label},{pred},{},{},{},{},{},{}\n",
            d.score,
            r.x,
            r.y,
            r.w,
            r.h,
            pixel_check(img)
        ));
    });
    println!("label total reject false_empty correct wrong");
    for (i, v) in totals.iter().enumerate() {
        println!("{i:02} {v:?}")
    }
    create(out, cm.as_bytes());
    let known = |k: usize| totals[1..].iter().map(|r| r[k]).sum::<u32>();
    println!(
        "accepted correct {} wrong {} of {} / unfamiliar rejected {} of {}",
        known(3),
        known(4),
        known(0),
        totals[0][1],
        totals[0][0]
    );
    assert_eq!((known(0), totals[0][0]), (2640, 9680));
    assert_eq!(totals[0][2] + known(2), 0);
    assert!(known(3) * 10 >= 9 * known(0) && totals[0][1] * 10 >= totals[0][0] * 9);
}
fn main() {
    let a: Vec<_> = std::env::args().collect();
    match a[1].as_str() {
        "fit" => train(&a[2], &a[3], &a[4]),
        "score" => score(&a[2], &a[3], &a[4]),
        _ => panic!(),
    }
}
