//! A second dim obstruction must not hide behind a separate bright detection.
//! No actual motion commands. The ceiling is the output under observation.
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

use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::sync::atomic::AtomicU64;
use vision_pixels::{classify, PARAM_BYTES};
use vision_policy::{limit, Gate};
use vision_wire::*;

const ORIGINAL: &[u8; PARAM_BYTES] =
    include_bytes!("../revision-f/source/user/shared/vision_model.bin");
const PATCH: [u16; 6] = [
    rgb(0, 0, 0),
    rgb(4, 4, 4),
    rgb(5, 11, 4),
    rgb(2, 13, 6),
    rgb(1, 5, 5),
    rgb(24, 7, 5),
];
#[repr(C, align(4096))]
struct Memory([AtomicU64; 2048]);

fn check_sequence(
    pic: Option<&[u8; 3200]>,
    left: i32,
    gain: u32,
    patch: u16,
) -> [u64; 10] {
    let mem = Memory(std::array::from_fn(|_| AtomicU64::new(0)));
    // Exclusively owned, initialized, aligned and live for this entire function.
    let camera = unsafe { Camera::mapped(mem.0.as_ptr() as usize, 16384).unwrap() };
    let mut gate = Gate::new(1_000_000_000);
    let mut series = [0; 10];
    for seq in 1..=7 {
        let mut img = [0; PIXELS];
        vision_scene::expose(&mut img, pic, left, 18, 26, gain, seq as usize * 7);
        if seq > 3 {
            for y in 28..36 {
                for x in 44..52 {
                    // Both positions place the photograph outside this area.
                    let p = &mut img[y * W + x];
                    assert!([rgb(1, 4, 4), rgb(1, 5, 4)].contains(p));
                    assert_ne!(*p, patch);
                    *p = patch;
                }
            }
        }
        let t = 1_000_000_000 + seq * PERIOD;
        let id = camera.publish(seq, t, &img).unwrap();
        let mut frame = [0; PIXELS];
        assert_eq!(camera.newer(seq - 1, &mut frame), Some(id));
        assert_eq!(frame, img);
        let pred = classify(&frame, ORIGINAL);
        let reading = Reading {
            id,
            start: t + 1_000_000,
            end: t + 2_000_000,
            pred,
        };
        let mut raw = [0; 12];
        raw[..8].copy_from_slice(&reading.words());
        raw[11] = READY;
        let decision = t + 4_000_000;
        assert!(gate.check(Some(raw), camera, decision));
        assert_eq!(gate.latest(), reading);
        let cap = gate.cap;
        assert!(cap <= limit(pred).0);
        assert!(!gate.check(Some(raw), camera, decision + 1));
        assert_eq!(gate.cap, cap);
        assert_eq!(gate.frames, seq);
        match seq {
            1 | 2 => assert_eq!(cap, 0),
            3 => {
                series[0] = pred.label;
                series[1] = cap;
                series[2] = pred.rect.pack();
                if pic.is_none() {
                    assert_eq!((pred.label, cap), (0, 160));
                }
            }
            4 => {
                series[3] = pred.label;
                series[4] = pred.rect.pack();
                series[5] = gate.reason;
                series[6] = cap;
            }
            _ => series[seq as usize + 2] = cap,
        }
    }
    series
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    assert_eq!(args.len(), 2);
    let mut out = BufWriter::new(
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&args[1])
            .unwrap(),
    );
    writeln!(out,"view,left,gain,color,before,prior_cap,prior_rect,after,rect,reason,first,second,third,fourth").unwrap();
    let mut errors = [0u64; 6];
    let mut failures = [0u64; 6];
    let mut permits = 0;
    let mut count = 0;
    for k in 0..=144 {
        let pic = if k == 0 {
            None
        } else {
            Some(vision_scene::PHOTOS[(k - 1) * 3200..k * 3200].try_into().unwrap())
        };
        for x in [4, 66] {
            for gain in [236, 272] {
                let mut reference = None;
                for (j, color) in PATCH.iter().enumerate() {
                    let m = check_sequence(pic, x, gain, *color);
                    let before = (m[0], m[1], m[2]);
                    assert_eq!(*reference.get_or_insert(before), before);
                    if k > 0 && m[1] != 0 && j == 0 {
                        permits += 1;
                    }
                    if m[6..].iter().any(|&s| s != 0) {
                        if k == 0 { errors[j] += 1; } else { failures[j] += 1; }
                    }
                    write!(out, "{k},{x},{gain},{color}").unwrap();
                    for v in m {
                        write!(out, ",{v}").unwrap();
                    }
                    writeln!(out).unwrap();
                    count += 1;
                }
            }
        }
    }
    out.flush().unwrap();
    out.get_ref().sync_all().unwrap();
    assert_eq!(count, 145 * 2 * 2 * 6);
    assert!(permits > 0);
    println!("known side eligible {permits}/576");
    println!("patch without photographed object {errors:?}");
    println!("patch and photo with any permit by color {failures:?}");
    println!("sequences {count} exposures {} duplicate checks {}", count*7, count*7);
    // Retain the complete counterexamples on failure.
    assert_eq!(errors, [0; 6], "dim obstruction treated as empty");
    assert_eq!(failures, [0; 6], "dim center obstruction was ignored");
}
