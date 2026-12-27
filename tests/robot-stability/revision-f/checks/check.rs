//! Real guest algorithms, pure RAM fixtures. No firmware, guest I/O or motors.
extern crate alloc;
#[path = "../source/kernel/src/bootcfg.rs"]
pub mod bootcfg;
#[path = "../source/kernel/src/desktop/onboard_wire.rs"]
pub mod onboard_wire;
#[path = "../source/kernel/src/desktop/robot_packet.rs"]
pub mod robot_packet;
#[path = "../source/kernel/src/desktop/robot_port.rs"]
pub mod robot_port;
#[path = "../source/user/shared/slide_cdr.rs"]
pub mod slide_cdr;
#[path = "../source/user/shared/slide_control.rs"]
pub mod slide_control;
#[path = "../source/user/shared/slide_page.rs"]
pub mod slide_page;
#[path = "../source/kernel/src/desktop/vision_feed.rs"]
pub mod vision_feed;
#[path = "../source/user/shared/vision_pixels.rs"]
pub mod vision_pixels;
#[path = "../source/user/shared/vision_policy.rs"]
pub mod vision_policy;
#[path = "../source/kernel/src/desktop/vision_scene.rs"]
pub mod vision_scene;
#[path = "../source/user/shared/vision_wire.rs"]
pub mod vision_wire;
use slide_control::{Advice, Rail};
use slide_page::MS;
#[test]
fn inconsistent_receipts_never_appear_next_to_a_picture() {
    let mem = Pages::new();
    let c = mem.camera();
    let log = mem.journal();
    let mut source = vision_feed::Feed::new().unwrap();
    let joint = parked_joint(1, ARM, 130000);
    source.service(c, log, ARM, false, ARM, Some(&joint));
    let mut dst = [0; PIXELS];
    let id = c.newer(0, &mut dst).unwrap();
    let mut good = [0; WIDTH];
    let r = Reading {
        id,
        start: ARM + 1,
        end: ARM + 2,
        pred: classify(&dst, WEIGHTS),
    };
    good[1..9].copy_from_slice(&r.words());
    good[9] = 160;
    good[10] = CLEAR;
    good[11] = 2;
    good[12] = ARM + 4;
    for (i, (pos, value)) in [
        (3, Id::default().check),
        (9, 500),
        (10, BLOCKED),
        (12, ARM + 1),
        (16, i64::MIN as u64),
        (5, ARM + 10),
        (9, 48),
    ]
    .into_iter()
    .enumerate()
    {
        let mut bad = good;
        bad[pos] = value;
        bad[0] = i as u64 + 1;
        log.push(&bad);
        source.drain(log);
        source.select(log, 3, ARM + 15);
        assert!(source.view().is_none());
    }
    good[0] = 8;
    log.push(&good);
    source.drain(log);
    source.select(log, 3, ARM + 15);
    assert_eq!(source.view().unwrap().reading, r);
}
#[test]
fn vision_observations_do_not_form_link_credits() {
    use robot_port::Link;
    #[derive(Default)]
    struct Local(std::collections::VecDeque<u8>);
    impl Link for Local {
        fn prepare(&mut self) -> bool {
            self.0.clear();
            true
        }
        fn post(&mut self, b: &[u8; 8]) -> bool {
            if robot_packet::parse_ack(b).is_none() {
                return false;
            }
            self.0.extend(b);
            true
        }
        fn read(&mut self) -> Option<u8> {
            self.0.pop_front()
        }
    }
    let mut local = Local::default();
    assert!(local.prepare());
    let mut decoder = onboard_wire::Decoder::new();
    for kind in b"ACRPZ" {
        let mut hdr = [0; 8];
        hdr[..4].copy_from_slice(b"EYE1");
        hdr[4] = *kind;
        hdr[5] = 23;
        let crc = robot_packet::crc(&hdr[..6]);
        hdr[6..].copy_from_slice(&crc.to_le_bytes());
        assert!(!local.post(&hdr));
        for b in hdr {
            assert!(decoder.push(b).is_none())
        }
    }
    assert!(local.read().is_none());
    let good = robot_packet::ack(17, true);
    assert!(local.post(&good));
    assert_eq!(std::array::from_fn(|_| local.read().unwrap()), good);
    assert!(local.read().is_none())
}
use vision_pixels::{classify, PARAM_BYTES};
use vision_policy::*;
use vision_scene as scene;
use vision_wire::*;
const WEIGHTS: &[u8; PARAM_BYTES] = include_bytes!("../source/user/shared/vision_model.bin");
const ARM: u64 = 123 * MS;

#[repr(C, align(4096))]
struct Pages([std::sync::atomic::AtomicU64; 2560]);
impl Pages {
    fn camera(&self) -> &Camera {
        unsafe { Camera::mapped(self.0.as_ptr() as usize, 16384).unwrap() }
    }
    fn journal(&self) -> &Journal {
        unsafe { Journal::mapped(self.0[2048..].as_ptr() as usize, 4096).unwrap() }
    }
    fn new() -> Self {
        Self([const { std::sync::atomic::AtomicU64::new(0) }; 2560])
    }
}
fn raw(r: Reading) -> [u64; 12] {
    let mut v = [0; 12];
    v[..8].copy_from_slice(&r.words());
    v
}
fn oracle(k: u64, x: usize, w: usize) -> Prediction {
    match k {
        0 => Prediction {
            label: 0,
            score: 100,
            ..Default::default()
        },
        BLIND => Prediction::blind(),
        UNKNOWN => Prediction {
            label: UNKNOWN,
            ..Default::default()
        },
        _ => Prediction {
            label: k,
            score: 33,
            rect: Box2 {
                x: x as u8,
                y: 22,
                w: w as u8,
                h: 29,
            },
        },
    }
}
fn example(c: &Camera, seq: u64, ns: u64, p: Prediction) -> [u64; 12] {
    let img = [(seq as u16) ^ 123; PIXELS];
    raw(Reading {
        id: c.publish(seq, ns, &img).unwrap(),
        start: ns + 1,
        end: ns + 2,
        pred: p,
    })
}
#[test]
fn private_opt_in_requires_exact_profile_and_encoding() {
    use bootcfg::{FwCfgPort, FILE_DIR_SELECT};
    struct Fake {
        key: u16,
        pos: usize,
        dir: Vec<u8>,
        body: Vec<u8>,
    }
    impl FwCfgPort for Fake {
        fn select(&mut self, key: u16) {
            self.key = key;
            self.pos = 0
        }
        fn read_byte(&mut self) -> u8 {
            let src: &[u8] = match self.key {
                0 => b"QEMU",
                FILE_DIR_SELECT => &self.dir,
                0x30 => &self.body,
                _ => &[],
            };
            self.pos += 1;
            src.get(self.pos - 1).copied().unwrap_or(0)
        }
    }
    for (body, ok) in [
        (b"rgb-v1".as_slice(), true),
        (b"rgb-v1\0", true),
        (b"RGB-v1", false),
        (b"rgb-v2", false),
        (b"rgb-v1X", false),
        (b"rgb-v1\0\0", false),
        (b"", false),
    ] {
        for key in [
            "opt/aios.vision",
            "opt/aios.visio",
            "opt/aios.vision-x",
            "opt/aios.onboard",
        ] {
            let mut dir = 1u32.to_be_bytes().to_vec();
            dir.extend((body.len() as u32).to_be_bytes());
            dir.extend([0, 48, 0, 0]);
            dir.extend(key.as_bytes());
            dir.resize(68, 0);
            let mut f = Fake {
                key: 0,
                pos: 0,
                dir,
                body: body.to_vec(),
            };
            assert_eq!(
                robot_port::wants_vision(&mut f),
                key == "opt/aios.vision" && ok
            );
            assert!(!robot_port::requested(&mut f));
            assert_eq!(robot_port::profile(&mut f), 0);
        }
    }
    assert!(!robot_port::enabled() && !robot_port::vision() && robot_port::onboard() == 0);
}
#[test]
fn concurrent_snapshots_only_complete_frames() {
    let mem = Pages::new();
    let cam = mem.camera();
    let mut dst = [0; PIXELS];
    assert!(cam.newer(0, &mut dst).is_none());
    assert!(unsafe { Camera::mapped(1, 16384) }.is_none());
    assert!(unsafe { Camera::mapped(mem.0.as_ptr() as usize, 4096) }.is_none());
    assert!(unsafe { Journal::mapped(0, 4096) }.is_none());
    let mut prev = 0;
    let mut hits = 0;
    std::thread::scope(|s| {
        let tx = s.spawn(|| {
            for i in 1..=1800u64 {
                let src = std::array::from_fn(|n| (n as u16).wrapping_add(i as u16));
                let id = cam.publish(i, i + 500, &src).unwrap();
                assert!(cam.confirms(id));
                if i % 8 == 0 {
                    std::thread::yield_now()
                }
            }
        });
        while !tx.is_finished() {
            if let Some(id) = cam.newer(prev, &mut dst) {
                assert!(id.seq > prev);
                assert_eq!(id.ns, id.seq + 500);
                assert!(dst
                    .iter()
                    .enumerate()
                    .all(|(n, &v)| v == n as u16 + id.seq as u16));
                assert_eq!(id.check, pixel_check(&dst));
                prev = id.seq;
                hits += 1;
            }
        }
        tx.join().unwrap();
    });
    assert_eq!(cam.newer(1799, &mut dst).unwrap().seq, 1800);
    assert!(
        cam.newer(1800, &mut dst).is_none()
            && cam.publish(1800, 9999, &dst).is_none()
            && cam.publish(1801, 123, &dst).is_none()
    );
    println!(
        "Complete snapshots during writer: {hits}, latest {}",
        cam.sequence()
    );
}
#[test]
fn controller_exact_90ms_and_recovery_require_independent_frames() {
    let pages = Pages::new();
    let cam = pages.camera();
    let mut gate = Gate::new(ARM);
    let mut v = [0; 12];
    v[11] = READY;
    assert!(!gate.check(Some(v), cam, ARM));
    for n in 1..=3 {
        let t = ARM + n * PERIOD;
        v = example(cam, n, t, oracle(0, 0, 0));
        assert!(gate.check(Some(v), cam, t + 3));
        for r in 4..24 {
            assert!(!gate.check(Some(v), cam, t + r))
        }
        assert_eq!(gate.cap, if n < 3 { 0 } else { 160 });
    }
    let t = v[1] + TTL;
    assert!(!gate.check(Some(v), cam, t - 1));
    assert_eq!(gate.cap, 160);
    assert!(gate.check(Some(v), cam, t));
    assert_eq!((gate.cap, gate.reason), (0, STALE));
    assert!(!gate.check(Some(v), cam, t + 2));
    assert_eq!(gate.frames, 3);
    for n in 7..=9 {
        let t = ARM + n * PERIOD;
        let next = example(cam, n, t, oracle(0, 0, 0));
        gate.check(Some(next), cam, t + 3);
        assert_eq!(gate.cap, if n == 9 { 160 } else { 0 })
    }
    assert_eq!(gate.skipped, 3);
}
#[test]
fn tamper_replay_warp_and_torn_publications_hold() {
    for fault in 0..15 {
        let mem = Pages::new();
        let c = mem.camera();
        let mut g = Gate::new(ARM);
        let mut save = [0; 12];
        for n in 1..=3 {
            let t = ARM + n * PERIOD;
            save = example(c, n, t, oracle(0, 0, 0));
            g.check(Some(save), c, t + 3);
        }
        assert_eq!(g.cap, OPEN);
        let t = ARM + 4 * PERIOD;
        let mut v = example(c, 4, t, oracle(0, 0, 0));
        let mut now = t + 500;
        match fault {
            0 => v[1] += 1,
            1 => v[2] ^= 1,
            2 => v[0] = 3,
            3 => v[4] = now + 1,
            4 => v[3] = v[1] - 1,
            5 => v[5] = 999,
            6 => v[5] = 3,
            7 => v[6] = 1 << 40,
            8 => v[7] = 101,
            9 => v[4] = v[3] - 1,
            10 => now = ARM - 1,
            11 => v[0] = 0,
            12 => {
                v = save;
                v[4] += 1
            }
            13 => {
                for n in 5..=8 {
                    example(c, n, t + n, oracle(0, 0, 0));
                }
            }
            14 => (),
            _ => unreachable!(),
        }
        assert!(g.check((fault != 14).then_some(v), c, now), "fault {fault}");
        assert_eq!((g.cap, g.reason), (0, INVALID));
        assert!(!g.check(Some(save), c, t + 510));
        assert_eq!(g.cap, 0);
    }
}
#[test]
fn geometry_never_allows_the_middle_for_any_predicted_name() {
    for k in 1..=12 {
        for left in 2..92 {
            for w in 3..=94 - left {
                let p = oracle(k, left, w);
                let crosses = (left..left + w).any(|x| (36..60).contains(&x));
                let margin = (k == 2 || k == 3) && (left..left + w).any(|x| (31..65).contains(&x));
                assert_eq!(
                    limit(p),
                    if crosses || margin {
                        (0, BLOCKED)
                    } else {
                        (48, SIDE)
                    }
                );
            }
        }
    }
    assert_eq!(limit(oracle(13, 0, 0)), (0, UNFAMILIAR));
    assert_eq!(limit(oracle(14, 0, 0)), (0, LOST));
}
#[test]
fn mixed_restrictions_need_three_consecutive_votes_before_increase() {
    let mem = Pages::new();
    let c = mem.camera();
    let mut g = Gate::new(ARM);
    let mut seed = 0x5412u64;
    let mut votes = [0; 3];
    let mut seq = 0;
    let mut counts = [0usize; 3];
    for _ in 0..8000 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let gap = (seed >> 32) % 31 == 0;
        seq += if gap { 3 } else { 1 };
        let t = ARM + seq * PERIOD;
        let (p, proposal) = match (seed >> 16) % 17 {
            0 => (oracle(UNKNOWN, 0, 0), 0),
            1 => (Prediction::blind(), 0),
            2..=4 => (oracle(1, 40, 19), 0),
            5..=8 => (oracle(1, 64, 22), 48),
            _ => (oracle(0, 0, 0), 160),
        };
        let x = example(c, seq, t, p);
        if gap {
            votes = [0; 3]
        }
        votes.rotate_left(1);
        votes[2] = proposal;
        assert!(g.check(Some(x), c, t + 2_000));
        assert_eq!(g.cap, *votes.iter().min().unwrap());
        counts[match g.cap {
            0 => 0,
            48 => 1,
            160 => 2,
            _ => panic!(),
        }] += 1;
        for j in 0..7 {
            g.check(Some(x), c, t + (j + 1) * 4 * MS);
            assert_eq!(g.cap, *votes.iter().min().unwrap())
        }
    }
    assert!(counts.iter().all(|&n| n > 700), "{counts:?}");
}
#[test]
fn real_rail_can_only_lose_magnitude_and_stale_m1_still_holds() {
    let mut rail = Rail::new();
    let mut normal = Rail::new();
    let mut limited = false;
    let mut both = [false; 2];
    for i in 1..=6000 {
        let t = ARM + i * 4 * MS;
        if i != 1 && i % 121 < 116 {
            let a = Advice {
                tick: i - 1,
                seq: i - 1,
                sensed: t - 4 * MS,
                finished: t - 3 * MS,
                offset: 0,
            };
            rail.accept(a, t);
            normal.accept(a, t);
        }
        let rule = match i % 380 {
            100..=119 => 48,
            120..=126 => 0,
            127 => -1,
            128 => 161,
            _ => 160,
        };
        let before = rail.um;
        let raw = rail.step_with_limit(t, 0, rule);
        normal.step(t, 0);
        if i < 100 {
            assert_eq!(rail.data, normal.data)
        }
        let cap = if matches!(rule, 0 | 48 | 160) {
            rule
        } else {
            0
        };
        assert!(rail.speed.abs() <= cap && rail.speed.abs() <= raw.abs());
        assert!(rail.speed == 0 || rail.speed.signum() == raw.signum());
        if cap == 0 || i % 121 >= 118 {
            assert_eq!((rail.speed, rail.um, rail.data[5] & 1), (0, before, 1))
        }
        if rail.speed != 0 {
            both[(rail.speed > 0) as usize] = true
        }
        limited |= rail.speed != 0 && raw.abs() > cap;
        assert!(onboard_wire::screen(&rail.data, 0, t).is_some());
    }
    assert!(limited && both == [true, true]);
}
#[test]
fn no_label_or_clock_shortcut_when_only_the_pixels_change() {
    // Same pose, illumination, frame numbers and motion. Change only the RGB data.
    let mut counts = [0; 4];
    for angle in 0..12 {
        for (instance, truth) in [(9, 10), (1, 2), (3, 4), (0, 1)] {
            let k = (12 * instance + angle) * scene::BYTES;
            let photo = scene::PHOTOS[k..k + 3200].try_into().unwrap();
            for (x, want) in [(33, 0), (5, 48), (65, 48)] {
                let mut frame = [0; PIXELS];
                scene::expose(&mut frame, Some(photo), x, 17, 26, 260, 32);
                let p = classify(&frame, WEIGHTS);
                assert!(p.valid());
                assert_ne!(p.label, 0);
                if p.label == truth {
                    assert_eq!(limit(p).0, want);
                    counts[match truth {
                        10 => 0,
                        2 => 1,
                        4 => 2,
                        _ => 3,
                    }] += 1;
                } else {
                    assert_eq!(limit(p).0, 0)
                }
            }
        }
    }
    assert!(counts.iter().all(|&v| v >= 29), "{counts:?}");
}
#[test]
fn blank_clipped_noisy_multiple_and_missing_registration_fail_closed() {
    let mut im = [0; PIXELS];
    assert_eq!(classify(&im, WEIGHTS).label, BLIND);
    let photo = scene::PHOTOS[9 * 12 * 3200..9 * 12 * 3200 + 3200]
        .try_into()
        .unwrap();
    for phase in 0..200 {
        scene::expose(&mut im, None, 0, 0, 30, 256, phase);
        assert_eq!(limit(classify(&im, WEIGHTS)), (160, CLEAR));
        im[2012] = 0xffff;
        assert_eq!(limit(classify(&im, WEIGHTS)).0, 0);
        im.fill(0xffff);
        assert_eq!(limit(classify(&im, WEIGHTS)).0, 0);
        scene::expose(&mut im, Some(photo), -11, 20, 32, 256, phase);
        assert_eq!(limit(classify(&im, WEIGHTS)).0, 0);
        scene::expose(&mut im, Some(photo), 4, 20, 32, 256, phase);
        for y in 0..H {
            im.copy_within(y * W + 4..y * W + 36, y * W + 60)
        }
        assert_eq!(limit(classify(&im, WEIGHTS)).0, 0);
        im[1] = 0;
        assert_eq!(classify(&im, WEIGHTS).label, BLIND);
    }
}
#[test]
fn receipt_ring_overwrite_display_binding_and_expiry() {
    let mem = Pages::new();
    let c = mem.camera();
    let log = mem.journal();
    let mut feed = vision_feed::Feed::new().unwrap();
    let mut dst = [0; PIXELS];
    assert!(feed.view().is_none());
    let mut last = None;
    for seq in 1..=80 {
        let t = ARM + (seq - 1) * PERIOD;
        let joint = parked_joint(seq * 8, t, 130000);
        feed.service(c, log, ARM, false, t, Some(&joint));
        let id = c.newer(seq - 1, &mut dst).unwrap();
        let p = classify(&dst, WEIGHTS);
        let r = Reading {
            id,
            start: t + 1,
            end: t + 2,
            pred: p,
        };
        let mut row = [0; WIDTH];
        row[0] = seq;
        row[1..9].copy_from_slice(&r.words());
        row[9] = limit(p).0;
        row[10] = limit(p).1;
        row[11] = seq * 8 + 1;
        row[12] = t + 5;
        log.push(&row);
        feed.drain(log);
        feed.select(log, seq * 8, t + 10);
        assert_eq!(feed.view().map(|v| v.reading), last);
        feed.select(log, seq * 8 + 1, t + 10);
        let view = feed.view().unwrap();
        assert_eq!(view.pixels, &dst);
        assert_eq!(view.reading, r);
        assert_eq!(view.age, 10);
        feed.presented(seq * 8 + 1, t + 13);
        last = Some(r);
        feed.select(log, seq * 8 + 1, t + TTL);
        assert!(feed.view().is_none());
        if seq > 16 {
            assert!(log.get(seq - 16).is_none())
        }
    }
    feed.finish(log, None);
}

fn parked_joint(tick: u64, stamp: u64, um: u64) -> onboard_wire::Stats {
    let mut s = [0; slide_page::REPORT_WORDS];
    s[..6].copy_from_slice(&[tick, stamp, um, 0, 130, 1]);
    s
}

#[test]
fn camera_startup_does_not_use_a_ready_sentinel_or_no_joint() {
    for lab in [false, true] {
        let m = Pages::new();
        let (c, book) = (m.camera(), m.journal());
        let mut feed = vision_feed::Feed::new().unwrap();
        let mut sentinel = [0; slide_page::REPORT_WORDS];
        sentinel[31] = slide_page::READY;
        let good = parked_joint(1, ARM, 130000);
        feed.service(c, book, 0, lab, ARM, Some(&good));
        feed.service(c, book, ARM, lab, ARM - 1, Some(&good));
        feed.service(c, book, ARM, lab, ARM, None);
        for bad in [
            sentinel,
            parked_joint(0, ARM, 130000),
            parked_joint(1, ARM, 0),
            parked_joint(1, ARM - 1, 130000),
            parked_joint(1, ARM + 15 * MS, 130000),
        ] {
            feed.service(c, book, ARM, lab, ARM + 3 * MS, Some(&bad));
            assert_eq!(c.sequence(), 0);
            assert!(feed.view().is_none());
        }
        // A valid publication in the very same slot must still be used.
        feed.service(c, book, ARM, lab, ARM + 4 * MS, Some(&good));
        let mut dst = [0; PIXELS];
        let id = c.newer(0, &mut dst).unwrap();
        assert_eq!((id.seq, id.ns), (1, ARM + 4 * MS));
        let mut expected = [0; PIXELS];
        scene::snapshot(&mut expected, 1, 130000, lab);
        assert!(dst == expected);
        feed.service(c, book, ARM, lab, ARM + 5 * MS, Some(&good));
        assert_eq!(c.sequence(), 1);
    }
}

#[test]
fn only_valid_fresh_joint_reports_can_start_exposure() {
    let m = Pages::new();
    let (c, book) = (m.camera(), m.journal());
    let mut feed = vision_feed::Feed::new().unwrap();
    let t = ARM + 3 * PERIOD;
    let good = parked_joint(26, t - slide_page::SENSOR_TTL, 20000);
    for (i, x) in [
        (0, u64::from(robot_packet::TICK_MASK) + 1),
        (1, t - slide_page::SENSOR_TTL - 1),
        (1, t + 1),
        (2, 19999),
        (2, 480001),
        (3, 1),
        (4, 481),
        (5, 0),
        (6, 26),
        (8, t + 1),
    ] {
        let mut bad = good;
        bad[i] = x;
        feed.service(c, book, ARM, false, t, Some(&bad));
        assert_eq!(c.sequence(), 0);
    }
    feed.service(c, book, ARM, false, t, Some(&good));
    assert_eq!(c.sequence(), 4);
    let mut pixels = [0; PIXELS];
    let joint = parked_joint(34, t + PERIOD, 480000);
    feed.service(c, book, ARM, false, t + PERIOD, Some(&joint));
    let id = c.newer(4, &mut pixels).unwrap();
    assert_eq!(id.seq, 5);
    let mut expected = [0; PIXELS];
    scene::snapshot(&mut expected, 5, 480000, false);
    assert!(pixels == expected);
}

#[test]
fn exposure_needs_new_tick_and_time_and_recovers_after_a_gap() {
    let m = Pages::new();
    let (c, book) = (m.camera(), m.journal());
    let mut feed = vision_feed::Feed::new().unwrap();
    let first = parked_joint(2, ARM, 130000);
    feed.service(c, book, ARM, false, ARM, Some(&first));
    assert_eq!(c.sequence(), 1);
    let t = ARM + PERIOD;
    for s in [
        first,
        parked_joint(3, ARM, 130000),
        parked_joint(2, t, 130000),
        parked_joint(1, t, 130000),
    ] {
        feed.service(c, book, ARM, false, t, Some(&s));
        assert_eq!(c.sequence(), 1);
    }
    let good = parked_joint(10, t, 130000);
    feed.service(c, book, ARM, false, t, Some(&good));
    assert_eq!(c.sequence(), 2);
    let mut dst = [0; PIXELS];
    let last = c.newer(1, &mut dst).unwrap();
    for i in 2..8 {
        feed.service(c, book, ARM, false, ARM + i * PERIOD, None);
        assert_eq!(c.sequence(), 2);
    }
    assert!(!last.unexpired(t + TTL));
    let end = ARM + 8 * PERIOD;
    let resumed = parked_joint(68, end, 260000);
    feed.service(c, book, ARM, false, end, Some(&resumed));
    assert_eq!(c.newer(2, &mut dst).unwrap().seq, 9);
}

// Exercise the production renderer and native compositor in ordinary memory.
// No firmware, external ports, motion devices or global target overrides.
#[path = "../source/kernel/src/desktop/look.rs"]
pub mod look;
#[path = "../source/kernel/src/desktop/robot_paint.rs"]
pub mod robot_paint;
#[path = "../source/kernel/src/desktop/robot_view.rs"]
pub mod robot_view;
#[path = "../source/kernel/src/desktop/wm.rs"]
pub mod wm;

mod camera_paint_tests {
    use super::*;
    use aios_text_render::{PixelFormat, Surface};
    use robot_packet::Frame;
    use robot_paint::{damage_for, draw_for, Content};
    use robot_view::{Panel, BASE, HEIGHT, WIDTH as PANEL};
    use vision_feed::Feed;
    use wm::{Compositor, Rect, ScreenInfo};
    const PITCH: usize = PANEL + 7;
    const WHOLE: Rect = Rect::new(0, 128, 488, 396);
    const SENSOR: Rect = Rect::new(0, 324, 488, 200);
    const FORMATS: [PixelFormat; 3] = [
        PixelFormat::GOP_BGR,
        PixelFormat::GOP_RGB,
        PixelFormat::Bgra8888,
    ];

    fn pose(n: u32) -> Frame {
        Frame {
            tick: n,
            position: (n.wrapping_mul(197) % 501) as u16,
            goal: [0, 20, 480, 111][(n % 4) as usize],
            speed: [-160, -48, 0, 48, 160][(n % 5) as usize],
            age_ms: [0, 101, 5, 12, 255][n as usize % 5],
            net_age_ms: (n % 251) as u8,
            flags: ((n % 8) as u8) << 2,
        }
    }
    fn host_panel() -> Panel {
        let mut p = Panel::new();
        p.mock_open();
        p.native = true;
        p.used = 1;
        p.gap = false;
        p
    }
    // Run the actual producer, classifier and receipt lookup. The display is
    // exercised independently from the controller's tests above.
    fn expose(m: &Pages, f: &mut Feed, n: u64) -> u64 {
        let now = ARM + (n - 1) * PERIOD;
        let tick = n * 8;
        let c = m.camera();
        let book = m.journal();
        let s = parked_joint(tick, now, 20_000 + (47891 * n) % 460_000);
        f.service(c, book, ARM, false, now, Some(&s));
        let mut im = [0; PIXELS];
        let id = c.newer(n - 1, &mut im).unwrap();
        let pred = classify(&im, WEIGHTS);
        let reading = Reading {
            id,
            start: now + 12000,
            end: now + 223000,
            pred,
        };
        let mut a = [0; vision_wire::WIDTH];
        a[0] = book.total() + 1;
        a[1..9].copy_from_slice(&reading.words());
        (a[9], a[10]) = limit(pred);
        a[11] = tick + 1;
        a[12] = now + MS;
        book.push(&a);
        f.drain(book);
        f.select(book, tick + 1, now + 2 * MS);
        let displayed = f.view().unwrap();
        assert_eq!(displayed.reading, reading);
        assert_eq!(&im, displayed.pixels);
        now
    }
    fn plan(p: &Panel, base: Option<Frame>, feed: Option<&Feed>) -> Vec<Rect> {
        let mut rects = vec![];
        let old = base.map(|b| (b, b.position));
        assert!(damage_for(p, old, Content::Camera(feed), |r| {
            assert!(
                r.x >= 0
                    && r.y >= BASE as i32
                    && r.right() <= PANEL as i32
                    && r.bottom() <= HEIGHT as i32
            );
            assert!(r.w > 0 && r.h > 0);
            rects.push(r);
            true
        }));
        assert!(!rects.is_empty() && rects.len() <= 12);
        let mut passed_motion = false;
        for &r in &rects {
            if r.y >= 324 {
                assert!(!passed_motion, "camera copied after motion");
            } else {
                passed_motion = true;
            }
        }
        rects
    }
    fn draw_image(p: &Panel, feed: Option<&Feed>, fmt: PixelFormat) -> Vec<u32> {
        let marker = 0xcafe0001;
        let mut image = vec![marker; PITCH * HEIGHT + 13];
        let mut s = Surface::new(&mut image, PANEL, HEIGHT, PITCH, fmt).unwrap();
        assert!(draw_for(p, &mut s, Content::Camera(feed)));
        for row in image.chunks_exact(PITCH) {
            assert!(row[PANEL..].iter().all(|v| *v == marker));
        }
        assert!(image[..BASE * PITCH]
            .iter()
            .chain(image[PITCH * HEIGHT..].iter())
            .all(|v| *v == marker));
        image
    }

    #[test]
    fn only_an_acknowledged_fresh_picture_can_skip_the_image() {
        let page = Pages::new();
        let mut f = Feed::new().unwrap();
        let mut p = host_panel();
        p.current = Some(pose(1000));
        assert_eq!(plan(&p, None, Some(&f)), [WHOLE]);
        assert_eq!(plan(&p, Some(pose(9)), None)[0], SENSOR);
        assert!(!f.repeats_picture());
        let t = expose(&page, &mut f, 1);
        assert!(!f.repeats_picture());
        f.select(page.journal(), 13, t + 15 * MS);
        assert_eq!(plan(&p, Some(pose(9)), Some(&f))[0], SENSOR);
        f.presented(13, t + 16 * MS);
        assert!(f.repeats_picture());
        assert_eq!(plan(&p, Some(pose(9)), Some(&f))[0].y, 418);
        for base in [None, Some(pose(1000)), Some(pose(1010))] {
            assert_eq!(plan(&p, base, Some(&f)), [WHOLE]);
        }
        p.gap = true;
        assert_eq!(plan(&p, Some(pose(9)), Some(&f)), [WHOLE]);
        p.gap = false;
        for dt in [TTL - 1, TTL, TTL + MS] {
            f.select(page.journal(), 17, t + dt);
            assert_eq!(f.repeats_picture(), dt < TTL);
            assert_eq!(plan(&p, Some(pose(9)), Some(&f))[0] == SENSOR, dt >= TTL);
            f.presented(17, t + dt + 1);
        }
        let t2 = expose(&page, &mut f, 5);
        assert!(!f.repeats_picture());
        assert_eq!(plan(&p, Some(pose(9)), Some(&f))[0], SENSOR);
        f.presented(41, t2 + 4 * MS);
        assert!(f.repeats_picture());
        // A gap in the available receipt list invalidates the prior visible ID.
        f.select(page.journal(), 0, t2 + 9 * MS);
        assert!(f.view().is_none());
        f.presented(0, t2 + 9 * MS);
        assert!(!f.repeats_picture());
        f.select(page.journal(), 44, t2 + 14 * MS);
        assert!(f.view().is_some() && !f.repeats_picture());
        assert_eq!(plan(&p, Some(pose(9)), Some(&f))[0], SENSOR);
    }

    #[test]
    fn every_region_can_refuse_before_a_partial_paint() {
        let page = Pages::new();
        let mut f = Feed::new().unwrap();
        let t = expose(&page, &mut f, 1);
        let mut p = host_panel();
        p.current = Some(pose(54));
        let old = pose(19);
        for reuse in [false, true] {
            assert_eq!(f.repeats_picture(), reuse);
            let rects = plan(&p, Some(old), Some(&f));
            assert!(rects.len() >= 4);
            for i in 0..rects.len() {
                let mut got = vec![];
                let mut drew = false;
                let ok = damage_for(
                    &p,
                    Some((old, old.position)),
                    Content::Camera(Some(&f)),
                    |r| {
                        got.push(r);
                        got.len() != i + 1
                    },
                ) && {
                    drew = true;
                    true
                };
                assert!(!ok && !drew);
                assert_eq!(&got[..], &rects[..=i]);
                assert_eq!(plan(&p, None, Some(&f)), [WHOLE]);
            }
            f.presented(10, t + 3 * MS);
        }
    }

    #[test]
    fn three_formats_match_full_pixels_after_every_camera_update() {
        for fmt in FORMATS {
            let m = Pages::new();
            let mut f = Feed::new().unwrap();
            let mut p = host_panel();
            let mut shown = draw_image(&p, None, fmt);
            let mut old = None;
            let mut tiny = 0;
            let mut newpics = 0;
            for n in 1..=112 {
                let t = expose(&m, &mut f, n);
                for offset in [2, 19] {
                    let tick = (8 * n + if offset == 2 { 1 } else { 5 }) as u32;
                    f.select(m.journal(), tick as u64, t + offset * MS);
                    p.current = Some(pose(tick));
                    let rects = plan(&p, old, Some(&f));
                    if offset == 19 {
                        assert!(f.repeats_picture());
                        let sensor_area: u32 =
                            rects.iter().filter(|r| r.y >= 324).map(|r| r.w * r.h).sum();
                        assert!(sensor_area <= 11000);
                        assert!(rects.iter().all(|r| !r.contains(130, 385)));
                        tiny += 1
                    } else if old.is_some() {
                        assert!(!f.repeats_picture() && rects[0] == SENSOR);
                        newpics += 1
                    }
                    let actual = draw_image(&p, Some(&f), fmt);
                    for r in &rects {
                        for y in r.y..r.bottom() {
                            let i = y as usize * PITCH + r.x as usize;
                            shown[i..i + r.w as usize].copy_from_slice(&actual[i..i + r.w as usize])
                        }
                    }
                    assert!(
                        shown == actual,
                        "missed pixel at camera {n} age {offset} {:?}",
                        shown.iter().zip(&actual).position(|(a, b)| a != b)
                    );
                    f.presented(tick as u64, t + offset * MS + 1);
                    old = p.current;
                }
            }
            assert_eq!((tiny, newpics), (112, 111));
            f.select(m.journal(), 1000, ARM + 114 * PERIOD + TTL);
            assert_eq!(
                plan(
                    &p,
                    old.map(|mut b| {
                        b.tick -= 1;
                        b
                    }),
                    Some(&f)
                )[0],
                SENSOR
            );
            assert!(
                draw_image(&p, Some(&f), fmt) != shown,
                "must visibly retire obsolete view"
            );
        }
    }

    #[test]
    fn real_compositor_keeps_repeated_photo_and_updates_status_on_retry() {
        for fmt in FORMATS {
            let page = Pages::new();
            let mut f = Feed::new().unwrap();
            let mut wm = Compositor::new(ScreenInfo::new(1280, 800, fmt)).unwrap();
            let left = wm
                .create_window("Robotics", Rect::new(12, 242, 490, 546))
                .unwrap();
            let right = wm
                .create_window("Readout", Rect::new(514, 40, 754, 748))
                .unwrap();
            let cover = wm
                .create_window("Occluder", Rect::new(32, 548, 155, 103))
                .unwrap();
            assert!(wm
                .with_window_surface(cover, |s| s.clear(0xff817163))
                .is_some());
            assert!(wm.focus_successor(Some(left)).is_some());
            let mut shown = vec![0; 1280 * 800];
            let mut p = host_panel();
            let mut old = None;
            let mut same = 0;
            let mut reduced = 0;
            for n in 1..=45 {
                let t = expose(&page, &mut f, n);
                for offset in [2, 19] {
                    let tick = (8 * n + if offset == 2 { 1 } else { 5 }) as u32;
                    if n == 18 && offset == 2 {
                        assert!(wm.raise(left));
                    }
                    if n == 32 && offset == 2 {
                        assert!(wm.raise(cover));
                    }
                    if n % 4 == 0 {
                        let _ = wm.set_pointer((n * 19 % 460) as i32, 600 + (n % 10) as i32);
                    }
                    f.select(page.journal(), tick as u64, t + offset * MS);
                    let frame = pose(tick);
                    p.current = Some(frame);
                    let mode = Content::Camera(Some(&f));
                    for r in plan(&p, old, Some(&f)) {
                        assert!(wm.damage_window_rect(left, r));
                    }
                    assert_eq!(
                        wm.with_window_surface(left, |s| draw_for(&p, s, mode)),
                        Some(true)
                    );
                    let foot = wm
                        .with_window_surface(right, |s| {
                            robot_paint::motion_line(s, 33, Some(frame))
                        })
                        .unwrap()
                        .unwrap();
                    assert!(wm.damage_window_rect(right, foot));
                    let fail = n == 21 && offset == 2;
                    let pixels = wm.compose_and_present(|plan, src, _| {
                        for rect in plan.rects() {
                            for y in rect.y..rect.y + rect.h {
                                let i = 1280 * y + rect.x;
                                shown[i..i + rect.w].copy_from_slice(&src[i..i + rect.w])
                            }
                            if fail {
                                return plan.pixels - 1;
                            }
                        }
                        plan.pixels
                    });
                    if fail {
                        assert_eq!(pixels, 0);
                        old = None;
                        assert!(!f.repeats_picture());
                        continue;
                    }
                    if n == 21 && offset == 19 {
                        assert_eq!(pixels, 1280 * 800);
                    }
                    if offset == 19 && pixels < 55_000 {
                        reduced += 1;
                    }
                    wm.damage_all();
                    assert_eq!(wm.compose().pixels, 1280 * 800);
                    assert!(
                        shown == wm.back_buffer(),
                        "missed composed pixels at tick {tick}"
                    );
                    f.presented(tick as u64, t + offset * MS + 1);
                    old = Some(frame);
                    same += 1;
                }
            }
            assert_eq!(same, 89);
            assert!(reduced >= 40);
            wm.dispose()
        }
    }

    #[test]
    fn no_feed_never_reuses_a_missing_motion_panel() {
        struct Never;
        impl robot_port::Link for Never {
            fn prepare(&mut self) -> bool {
                panic!("host must not open a port")
            }
            fn read(&mut self) -> Option<u8> {
                panic!("host must not read a port")
            }
            fn post(&mut self, _: &[u8; robot_packet::ACK_BYTES]) -> bool {
                panic!("host must not send")
            }
        }
        let mut p = Panel::new();
        let r = (12, 242, 490, 546);
        assert!(robot_view::fits(r, 1280, 800));
        assert_eq!(p.attach(r, 1280, 800), r);
        assert!(!p.poll(&mut Never, 0, 1));
        let mut buf = vec![3; PANEL * HEIGHT];
        assert!(!p.draw(&mut Surface::new(&mut buf, PANEL, HEIGHT, PANEL, FORMATS[0]).unwrap()));
        let mut active = host_panel();
        active.gap = true;
        active.current = Some(pose(10));
        assert_eq!(plan(&active, Some(pose(8)), None), [WHOLE]);
        let image = draw_image(&active, None, FORMATS[0]);
        active.current = None;
        assert!(image == draw_image(&active, None, FORMATS[0]));
        active.gap = false;
        active.current = Some(pose(10));
        assert!(image != draw_image(&active, None, FORMATS[0]));
    }
}

// An exposure is sampled before its release time is known. Never make the
// poll consume a slot that the release cannot still service.
mod snapshot_release {
    use super::slide_control::{Grid, ReleaseWatch};
    use super::slide_page::PERIOD as P;

    fn initial(start: u64) -> (Grid, ReleaseWatch) {
        (
            Grid {
                next: start,
                missed: 0,
            },
            ReleaseWatch::new(start),
        )
    }

    #[test]
    fn old_two_clock_pattern_can_duplicate_a_slot() {
        let start = 17 * P;
        let (mut split, mut tally) = initial(start);
        assert!(split.due(start + P - 1));
        tally.release(start, start + P);
        assert_eq!((split.missed, tally.other_losses), (0, 1));
        // Both this old release and the next would occupy interval one.
        assert!(split.due(start + P + 1));
        let (mut g, mut w) = initial(start);
        assert_eq!(
            g.release_after_sample(&mut w, start + P - 1, start + P),
            Some(P)
        );
        assert_eq!((g.next, g.missed, w.other_losses), (start + 2 * P, 1, 1));
        assert_eq!(
            g.release_after_sample(&mut w, start + P + 1, start + P + 1),
            None
        );
    }

    #[test]
    fn crossing_boundaries_preserves_the_original_phase() {
        for periods in [0u64, 1, 2, 17, 39, 4096, 1_000_000] {
            for tail in [0u64, 1, P / 2, P - 1] {
                let start = 37_000_001;
                let end = start + periods * P + tail;
                for poll in [start, start + (end - start) / 2, end] {
                    let (mut g, mut w) = initial(start);
                    assert_eq!(g.release_after_sample(&mut w, poll, end), Some(end - start));
                    assert_eq!(g.next, start + (periods + 1) * P);
                    assert_eq!(g.missed, periods);
                    assert_eq!(w.other_losses, periods);
                    assert_eq!(w.worst_late, end - start);
                    assert_eq!(g.release_after_sample(&mut w, end, end), None);
                    let due = g.next;
                    assert_eq!(g.release_after_sample(&mut w, due, due), Some(0));
                    assert_eq!(g.next, due + P);
                    assert_eq!(g.missed, periods);
                }
            }
        }
    }

    #[test]
    fn release_failure_is_atomic_including_timer_state() {
        let start = 6_001 * P;
        let (mut g, mut w) = initial(start);
        w.resumed(start - P, start + P, start);
        let saved = w.counters();
        for (poll, release) in [
            (start - 1, start + 3 * P),
            (start + 2 * P, start + P),
            (start + P, u64::MAX),
        ] {
            assert_eq!(g.release_after_sample(&mut w, poll, release), None);
            assert_eq!((g.next, g.missed, w.counters()), (start, 0, saved));
        }
        g.missed = u64::MAX;
        assert_eq!(g.release_after_sample(&mut w, start + P, start + P), None);
        assert_eq!((g.next, g.missed, w.counters()), (start, u64::MAX, saved));
        g.missed = 0;
        assert_eq!(
            g.release_after_sample(&mut w, start + P, start + 3 * P),
            Some(3 * P)
        );
        assert_eq!(
            (g.missed, w.sleep_losses, w.other_losses, w.parked_releases),
            (3, 1, 2, 1)
        );
    }

    #[test]
    fn overrun_partitions_work_sleep_and_after_snapshot_loss() {
        let (mut g, mut w) = initial(9 * P);
        w.published(8 * P, 11 * P + 17);
        assert_eq!(
            g.release_after_sample(&mut w, 11 * P + 39, 16 * P + 90),
            Some(7 * P + 90)
        );
        assert_eq!(
            (g.missed, w.work_losses, w.sleep_losses, w.other_losses),
            (7, 2, 0, 5)
        );
        w.published(16 * P + 90, 16 * P + 99);
        w.resumed(16 * P + 120, 19 * P + 1, 17 * P);
        assert_eq!(
            g.release_after_sample(&mut w, 19 * P + 10, 22 * P + 50),
            Some(5 * P + 50)
        );
        assert_eq!(
            (g.missed, w.work_losses, w.sleep_losses, w.other_losses),
            (12, 2, 2, 8)
        );
        assert_eq!(g.next, 23 * P);
        assert_eq!(w.counters()[3..6].iter().sum::<u64>(), g.missed);
    }

    #[test]
    fn twenty_thousand_release_oracle_never_reuses_a_bucket() {
        let origin = 321_056_901;
        let (mut g, mut w) = initial(origin);
        let mut bucket = 0u128;
        let mut seed = 0x9cc6_7423_9f01_eabau64;
        let mut rnd = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for i in 1..=20_000u64 {
            let due = origin + bucket as u64 * P;
            assert_eq!(g.next, due);
            let poll = due + rnd() % (if i % 11 == 0 { 15 * P } else { P });
            let release = poll + rnd() % (if i % 7 == 0 { 40 * P } else { P });
            let extra = (release - due) as u128;
            let actual = (release as u128 - origin as u128) / (P as u128);
            match i % 3 {
                0 => w.published(due - P, due + (poll - due) / 2),
                1 => w.resumed(due - 800, due + (poll - due) / 2, due),
                _ => {}
            }
            assert_eq!(
                g.release_after_sample(&mut w, poll, release),
                Some(extra as u64)
            );
            assert!(actual >= bucket);
            bucket = actual + 1;
            assert_eq!(g.next as u128, origin as u128 + bucket * P as u128);
            assert!(g.next > release && g.next - release <= P);
            assert_eq!(g.missed, bucket as u64 - i);
            let current = w.counters();
            assert_eq!(current[3] + current[4] + current[5], g.missed);
            assert!(
                current[7] <= g.missed && current[9] <= g.missed && current[6] + current[14] <= i
            );
            assert_eq!(g.release_after_sample(&mut w, release, release), None);
            assert_eq!(current, w.counters());
        }
    }

    #[test]
    fn single_clock_behavior_remains_identical() {
        let (mut a, mut wa) = initial(12_011_007);
        let (mut b, mut wb) = initial(a.next);
        for (i, late) in [0, 1, P, 2 * P + 40, 99 * P - 1, 3, 30 * P, 9999]
            .into_iter()
            .cycle()
            .take(800)
            .enumerate()
        {
            let due = a.next;
            let now = due + late;
            if i % 2 == 0 {
                wa.resumed(due - 20, now, due);
                wb.resumed(due - 20, now, due);
            }
            assert!(a.due(now));
            wa.release(due, now);
            assert_eq!(b.release_after_sample(&mut wb, now, now), Some(late));
            assert_eq!(
                (b.next, b.missed, wb.counters()),
                (a.next, a.missed, wa.counters())
            );
        }
    }
}

mod protected_strip {
    use super::*;

    fn belt(phase: usize) -> Rgb {
        let mut img = [0; PIXELS];
        scene::expose(&mut img, None, 0, 0, 26, 256, phase);
        img
    }

    fn held(img: &Rgb) {
        let p = classify(img, WEIGHTS);
        assert!(p.valid());
        assert_eq!(limit(p).0, 0, "unexpected release {p:?}");
    }

    #[test]
    fn moving_registered_belt_still_clears_and_retains_all_marks() {
        for phase in 0..=700 {
            let img = belt(phase);
            let p = classify(&img, WEIGHTS);
            assert_eq!((p.label, p.score, limit(p)), (0, 100, (OPEN, CLEAR)));
        }
    }

    #[test]
    fn every_changed_dark_rgb565_color_holds_an_otherwise_empty_lane() {
        let mut img = belt(73);
        let at = 31 * W + 52;
        let clean = img[at];
        let mut checked = 0;
        for red in 0..8 {
            for green in 0..16 {
                for blue in 0..8 {
                    let p = rgb(red, green, blue);
                    if p != clean {
                        img[at] = p;
                        held(&img);
                        checked += 1;
                    }
                }
            }
        }
        assert_eq!(checked, 1023);
    }

    #[test]
    fn single_changed_pixel_anywhere_in_travel_strip_stops_visible_side_target() {
        let mut img = [0; PIXELS];
        let mut checked = 0;
        for left in [4, 66] {
            let found = scene::PHOTOS[..144 * scene::BYTES]
                .chunks_exact(scene::BYTES)
                .any(|photo| {
                    scene::expose(
                        &mut img,
                        Some(photo.try_into().unwrap()),
                        left,
                        18,
                        26,
                        243,
                        91,
                    );
                    limit(classify(&img, WEIGHTS)).0 == CRAWL
                });
            assert!(found);
            for y in 2..H - 2 {
                for x in 36..60 {
                    let p = y * W + x;
                    img[p] ^= 1;
                    held(&img);
                    img[p] ^= 1;
                    checked += 1;
                }
            }
            assert_eq!(limit(classify(&img, WEIGHTS)).0, CRAWL);
        }
        assert_eq!(checked, 2880);
    }

    #[test]
    fn disconnected_low_contrast_shapes_hold_across_heights_gains_and_poses() {
        let mut observed = [0; 2];
        let mut count = 0;
        for (index, bytes) in scene::PHOTOS.chunks_exact(scene::BYTES).enumerate() {
            for (side, left) in [3, 64].into_iter().enumerate() {
                for (i, gain) in [225, 249, 274].into_iter().enumerate() {
                    let mut img = [0; PIXELS];
                    scene::expose(
                        &mut img,
                        Some(bytes.try_into().unwrap()),
                        left,
                        14 + (index % 7) as i32,
                        28,
                        gain,
                        index * 11 + i,
                    );
                    if limit(classify(&img, WEIGHTS)).0 == CRAWL {
                        observed[side] += 1;
                    }
                    for dy in 0..9 {
                        let x = 36 + (index + dy + i * 5) % 24;
                        let y = 2 + index * 3 % 52 + dy;
                        img[y * W + x] = [rgb(1, 6, 4), rgb(2, 11, 7), rgb(6, 2, 6)][i];
                    }
                    held(&img);
                    count += 1;
                }
            }
        }
        assert_eq!(count, 1152);
        assert!(observed.iter().all(|&v| v > 350), "{observed:?}");
    }

    #[test]
    fn authentic_palette_in_wrong_places_and_inconsistent_seam_do_not_clear() {
        for phase in 0..40 {
            for color in [
                rgb(1, 4, 4),
                rgb(1, 5, 4),
                rgb(3, 11, 7),
                rgb(2, 12, 7),
                rgb(2, 9, 6),
            ] {
                let mut img = belt(phase);
                for y in 25..33 {
                    img[y * W + 40..y * W + 49].fill(color);
                }
                held(&img);
            }
            let mut img = belt(phase);
            let other = belt(phase + 8);
            let idx = (37..59)
                .find(|&x| img[2 * W + x] != other[2 * W + x])
                .unwrap();
            img[2 * W + idx] = other[2 * W + idx];
            held(&img);
            let mut img = belt(phase);
            img[31 * W + 90] ^= 1;
            held(&img);
        }
    }

    #[test]
    fn detected_obstruction_revokes_immediately_and_rearms_only_after_three_fresh_views() {
        let mem = Pages::new();
        let c = mem.camera();
        let mut gate = Gate::new(ARM);
        for seq in 1..=10 {
            let mut img = belt(5 * seq as usize);
            if matches!(seq, 4 | 7) {
                for y in 28..36 {
                    img[y * W + 44..y * W + 52].fill(rgb(1, 5, 5));
                }
            }
            let t = ARM + seq * PERIOD;
            let id = c.publish(seq, t, &img).unwrap();
            let mut observed = [0; PIXELS];
            assert_eq!(c.newer(seq - 1, &mut observed), Some(id));
            let r = Reading {
                id,
                start: t + MS,
                end: t + 2 * MS,
                pred: classify(&observed, WEIGHTS),
            };
            let mut words = raw(r);
            words[11] = READY;
            assert!(gate.check(Some(words), c, t + 4 * MS));
            assert_eq!(gate.latest(), r);
            let expected = if matches!(seq, 3 | 10) { OPEN } else { 0 };
            assert_eq!(gate.cap, expected);
            if matches!(seq, 4 | 7) {
                assert_eq!((r.pred.label, gate.reason), (UNKNOWN, UNFAMILIAR));
            }
            for dt in 5..8 {
                assert!(!gate.check(Some(words), c, t + dt * MS));
                assert_eq!(gate.cap, expected);
            }
            assert_eq!(gate.frames, seq);
        }
    }
}
