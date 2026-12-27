//! Read-only witness. The input is a captured guest journal, never a label file.
//! Decode the framed transport independently and replay each published exposure.
//! The same image production and classifier code is used deliberately. A second
//! reader checks the route, geometry, decisions, placement, telemetry and render.
#[path = "revision-f/source/user/shared/slide_page.rs"]
pub mod slide_page;
#[path = "revision-f/source/user/shared/vision_pixels.rs"]
pub mod vision_pixels;
#[path = "revision-f/source/user/shared/vision_policy.rs"]
pub mod vision_policy;
#[path = "revision-f/source/kernel/src/desktop/vision_scene.rs"]
pub mod vision_scene;
#[path = "revision-f/source/user/shared/vision_wire.rs"]
pub mod vision_wire;

use std::{
    fs::{read, OpenOptions},
    io::{BufWriter, Write},
};
use vision_wire::*;
const MODEL: &[u8; vision_pixels::PARAM_BYTES] =
    include_bytes!("revision-f/source/user/shared/vision_model.bin");

fn crc(b: &[u8]) -> u16 {
    let mut x = 65535u16;
    for v in b {
        x ^= u16::from(*v) << 8;
        for _ in 0..8 {
            x = (x << 1) ^ if x & 32768 == 0 { 0 } else { 0x1021 };
        }
    }
    x
}
fn main() {
    let a: Vec<_> = std::env::args().collect();
    assert_eq!(a.len(), 4);
    let partial = a[3] == "interrupted";
    assert!(partial || a[3] == "complete");
    let stream = read(&a[1]).unwrap();
    let mut file = BufWriter::new(
        OpenOptions::new().write(true).create_new(true).open(&a[2]).unwrap(),
    );
    let mut buf = stream.as_slice();
    let mut arm = 0;
    let mut lab = false;
    let mut last = 0;
    let mut count = 0;
    let mut ended = false;
    let mut rgb = [0; PIXELS];
    while !buf.is_empty() {
        assert!(!ended);
        if partial && buf.len() < 6 { break; }
        assert_eq!(&buf[0..4], b"EYE1");
        let kind = buf[4];
        let words = match kind {
            b'A' => 6,
            b'C' | b'P' => 5,
            b'R' => 23,
            b'Z' => 8,
            _ => panic!("bad type"),
        };
        assert_eq!(usize::from(buf[5]), words);
        let n = 8 + 8 * words;
        if partial && buf.len() < n { break; }
        assert_eq!(crc(&buf[..n-2]), u16::from_le_bytes(buf[n-2..n].try_into().unwrap()));
        let field = |i: usize| u64::from_le_bytes(buf[6 + i * 8..14 + i * 8].try_into().unwrap());
        match kind {
            b'A' => {
                assert_eq!(arm, 0);
                assert_eq!([field(1), field(2), field(3), field(4)], [PERIOD, TTL, W as u64, H as u64]);
                assert!(field(0) > 0 && field(5) <= 1);
                arm = field(0);
                lab = field(5) == 1;
            }
            b'C' => {
                let seq = field(0);
                assert!(arm != 0 && seq > last && seq <= 250_000);
                assert_eq!(seq, (field(1) - arm) / PERIOD + 1);
                assert!(!vision_scene::silent(seq, lab));
                let pos = field(4);
                assert!((20_000..=480_000).contains(&pos));
                vision_scene::snapshot(&mut rgb, seq, pos, lab);
                let digest = pixel_check(&rgb);
                assert_eq!(digest, field(2), "replay frame {}", seq);
                let pred = vision_pixels::classify(&rgb, MODEL);
                assert!(pred.valid());
                let (limit, kind) = vision_policy::limit(pred);
                let route = vision_scene::route(seq, lab).map_or(0, |x| 1 + x as u64);
                for w in [seq, route, pred.label, pred.rect.pack(), pred.score, digest, limit, kind] {
                    file.write_all(&w.to_le_bytes()).unwrap();
                }
                for px in rgb { file.write_all(&px.to_le_bytes()).unwrap(); }
                count += 1;
                last = seq;
            }
            b'Z' => {
                assert_eq!(count, field(1));
                ended = true;
            }
            _ => assert!(arm != 0),
        }
        buf = &buf[n..];
    }
    assert!(count > 100 && ended != partial && lab);
    file.flush().unwrap();
    file.get_ref().sync_all().unwrap();
    println!("pixel checks {count}, complete {ended}, unused tail {}", buf.len());
}
