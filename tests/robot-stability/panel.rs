
#[path = "../source/kernel/src/desktop/scanout.rs"]
pub mod scanout;
#[path = "../../servo_infer.rs"]
pub mod servo_infer;

#[cfg(test)]
mod end_to_end {
    use super::*;
    use aios_text_render::PixelFormat;
    use robot_paint::{damage_for, draw_for, motion_line, servo_damage_for, servo_draw_for, Content};
    use robot_view::Panel;
    use scanout::{Chain, Device, Rect as Patch, WIDTH as SW, HEIGHT as SH};
    use wm::{Compositor, Rect, ScreenInfo};

    struct Display<'a> {
        pages: &'a mut [Vec<u32>],
        visible: &'a mut usize,
        src: &'a [u32],
        cut: bool,
    }
    impl Device for Display<'_> {
        fn visible_y(&mut self) -> u16 {
            (*self.visible * SH) as u16
        }
        fn copy(&mut self, slot: usize, Patch(x, y, w, h): Patch) -> usize {
            assert!((1..=3).contains(&slot));
            assert_ne!(slot, *self.visible);
            assert!(x + w <= SW && y + h <= SH);
            let count = if self.cut { h / 2 } else { h };
            for row in y..y + count {
                let start = row * SW + x;
                self.pages[slot][start..start+w].copy_from_slice(&self.src[start..start+w]);
            }
            count * w
        }
        fn select_y(&mut self, y: u16) {
            assert!(!self.cut);
            assert_eq!(y as usize % SH, 0);
            *self.visible = y as usize / SH;
        }
    }

    struct Desktop {
        wm: Compositor,
        cam: wm::WinId,
        side: wm::WinId,
        cover: wm::WinId,
    }
    impl Desktop {
        fn new(fmt: PixelFormat) -> Self {
            let mut wm = Compositor::new(ScreenInfo::new(1280, 800, fmt)).unwrap();
            let cam = wm.create_window("Robotics", Rect::new(13, 231, 490, 546)).unwrap();
            let side = wm.create_window("Readout", Rect::new(519, 39, 741, 748)).unwrap();
            let cover = wm.create_window("Status", Rect::new(33, 577, 171, 137)).unwrap();
            wm.with_window_surface(cover, |s| s.clear(0xff826127)).unwrap();
            Self { wm, cam, side, cover }
        }
        fn draw(&mut self, p: &Panel, old: Option<(robot_packet::Frame,u16)>,
                feed: &vision_feed::Feed, n: u64, incremental: bool) {
            if n % 73 == 19 {
                assert!(self.wm.raise(self.cam));
            } else if n % 73 == 47 {
                assert!(self.wm.raise(self.cover));
            }
            if n % 3 == 0 {
                let _ = self.wm.set_pointer((n * 73 % 1280) as i32, (n * 29 % 800) as i32);
            }
            let mode = Content::Camera(Some(feed));
            assert_eq!(self.wm.with_window_surface(self.cam, |s| {
                if incremental { servo_draw_for(p, s, mode, old) } else { draw_for(p, s, mode) }
            }), Some(true));
            let foot = self.wm.with_window_surface(self.side, |s| motion_line(s, 33, p.current)).unwrap().unwrap();
            if incremental {
                assert!(servo_damage_for(p, old, mode, |r| self.wm.damage_window_rect(self.cam, r)));
                assert!(self.wm.damage_window_rect(self.side, foot));
            } else {
                self.wm.damage_all();
                assert_eq!(self.wm.compose().pixels, SW*SH);
            }
        }
    }

    #[test]
    fn frames_survive_worker_and_page_loss() {
        let name = std::env::var("FORMAT").unwrap();
        let format = match name.as_str() {
            "bgr" => PixelFormat::GOP_BGR,
            "rgb" => PixelFormat::GOP_RGB,
            "bgra" => PixelFormat::Bgra8888,
            _ => panic!("invalid pixel format"),
        };
        let pages = Pages::new();
        let (cam, book) = (pages.camera(), pages.journal());
        let mut feed = vision_feed::Feed::new().unwrap();
        let mut gate = Gate::new(ARM);
        let mut rail = Rail::new();
        let mut model = slide_control::Model::new();
        let mut bitmap = [0; PIXELS];
        let mut raw = [0u64; 12];
        raw[11] = READY;
        let mut previous_id = 0;
        let mut ordinal = 0;
        let mut chain = Chain::new();
        let mut monitors = vec![vec![0x5a17f3cd; SW*SH]; 4];
        let mut visible = 0;
        let mut p = Panel::new();
        p.mock_open();
        p.native = true;
        p.used = 1;
        p.gap = false;
        const PITCH: usize = 495;
        const CANARY: u32 = 0xcafe1711;
        const CLIENT: usize = PITCH * 524 + 13;
        let mut clients = [PixelFormat::GOP_BGR, PixelFormat::GOP_RGB, PixelFormat::Bgra8888]
            .map(|fmt| (fmt, vec![CANARY; CLIENT], vec![CANARY; CLIENT]));
        let (mut checked, mut cached, mut segmented) = (0, 0, 0);
        let mut fast = Desktop::new(format);
        let mut full = Desktop::new(format);
        let mut old = None;
        let mut last_frame = 0;
        let mut retried = false;
        let mut visits = [0;4];
        let mut good = 0;
        let mut failed = 0;
        let mut reused = 0;
        let mut partial = 0;
        let mut stale = [0;2];
        let mut held = [0;3];
        let mut moved = [0;4];
        let mut center_holds = 0;
        let mut classified = 0;
        let mut seen = 0;
        for i in 1..=1500u64 {
            let now = ARM + 4*i*MS;
            let no_capture = (342..428).contains(&i);
            let no_prediction = (751..849).contains(&i);
            let no_advice = (1206..1306).contains(&i);
            if !no_capture {
                feed.service(cam, book, ARM, false, now - 3*MS, Some(&rail.data));
            }
            if !no_prediction {
                if let Some(id) = cam.newer(previous_id, &mut bitmap) {
                    assert_eq!(pixel_check(&bitmap), id.check);
                    previous_id = id.seq;
                    let r = Reading {id, start:now-2*MS, end:now-MS, pred:classify(&bitmap, WEIGHTS)};
                    raw[..8].copy_from_slice(&r.words());
                    classified += 1;
                }
            }
            if i > 1 && !no_advice {
                let a = Advice { seq:i-1, tick:i-1, sensed:now-4*MS, finished:now-MS,
                    offset:model.infer(i-1, rail.um as u64, rail.speed) };
                assert!(rail.accept(a, now), "advice {i}");
            }
            let change = gate.check(Some(raw), cam, now);
            let (before, velocity) = (rail.um, rail.speed);
            let normal = rail.step_with_limit(now, 0, gate.cap as i64);
            assert_eq!(rail.tick, i);
            assert!(rail.speed.unsigned_abs() <= gate.cap);
            if gate.reason == BLOCKED {
                assert_eq!((rail.um, rail.speed), (before, 0));
                center_holds += 1;
            }
            for (k, range) in [(368..428), (777..849), (1232..1306)].into_iter().enumerate() {
                if range.contains(&i) {
                    assert_eq!((rail.um, rail.speed), (before,0), "expired source {k} step {i}");
                    if k != 2 {
                        assert_eq!((gate.cap, gate.reason), (0, STALE));
                    }
                    held[k] += 1;
                }
            }
            if rail.um != before {
                match i {
                    1..=341 => moved[0] += 1,
                    428..=750 => moved[1] += 1,
                    849..=1205 => moved[2] += 1,
                    1306.. => moved[3] += 1,
                    _ => {}
                }
            }
            if change || ordinal == 0 {
                ordinal += 1;
                let mut entry = [0;23];
                entry[0] = ordinal;
                entry[1..9].copy_from_slice(&gate.latest().words());
                entry[9..].copy_from_slice(&[gate.cap,gate.reason,i,now,rail.um as u64,velocity as u64,
                    normal as u64,rail.speed as u64,rail.data[5],rail.data[6],rail.data[7],rail.data[8],
                    gate.frames,gate.skipped]);
                book.push(&entry);
            }
            feed.drain(book);
            if i % 4 != 0 { continue; }
            let n = i/4;
            feed.select(book, i, now);
            let view = feed.view();
            if (368..428).contains(&i) || (777..849).contains(&i) {
                assert!(view.is_none());
                assert_eq!(feed.status(), "Camera expired");
                stale[usize::from(i > 500)] += 1;
            }
            let picture = if let Some(v) = view {
                assert_eq!(v.reading, gate.latest());
                assert_eq!((v.cap,v.why), (gate.cap, gate.reason));
                assert_eq!(pixel_check(v.pixels), v.reading.id.check);
                assert_eq!(v.age, now-v.reading.id.ns);
                assert!(v.reading.id.unexpired(now) && v.tick <= i);
                seen += 1;
                v.reading.id.seq
            } else {
                assert!(matches!(gate.reason, BOOT | STALE | INVALID));
                0
            };
            let repeat = feed.repeats_picture();
            assert_eq!(repeat, picture != 0 && picture == last_frame);
            let frame = onboard_wire::screen(&rail.data,0,now).unwrap();
            p.current = Some(frame);
            p.history[0] = frame.position;
            // Validate the full unclipped client before the occluding status
            // window, including stride padding, tail and the area above BASE.
            let mode = Content::Camera(Some(&feed));
            let mut regular = vec![];
            assert!(damage_for(&p, old, mode, |r| { regular.push(r); true }));
            let mut patches = vec![];
            assert!(servo_damage_for(&p, old, mode, |r| { patches.push(r); true }));
            assert!(!patches.is_empty() && patches.len() <= 12);
            for r in &patches {
                assert!(r.x >= 0 && r.y >= 128 && r.w > 0 && r.h > 0);
                assert!(r.right() <= 488 && r.bottom() <= 524);
            }
            if old.is_some() && !repeat && feed.view().is_some() {
                assert_eq!(regular[0], Rect::new(0, 324, 488, 200));
                assert_eq!(patches[4..], regular[1..]);
                let work: u32 = patches[..4].iter().map(|r| r.w*r.h).sum();
                assert_eq!(work, 64_592);
                assert!(work * 3 < 488 * 200 * 2);
                segmented += 1;
                // Refusing any region must terminate staging immediately.
                for at in 1..=patches.len() {
                    let mut calls = 0;
                    assert!(!servo_damage_for(&p, old, mode, |r| {
                        assert_eq!(r, patches[calls]);
                        calls += 1;
                        calls != at
                    }));
                    assert_eq!(calls, at);
                }
            } else {
                assert_eq!(patches, regular);
                if old.is_some() && repeat { cached += 1; }
            }
            for (fmt, live, previous) in &mut clients {
                let mut reference = vec![CANARY; CLIENT];
                let mut surface = aios_text_render::Surface::new(
                    &mut reference, 488, 524, PITCH, *fmt).unwrap();
                assert!(draw_for(&p, &mut surface, mode));
                let mut surface = aios_text_render::Surface::new(
                    live, 488, 524, PITCH, *fmt).unwrap();
                assert!(servo_draw_for(&p, &mut surface, mode, old));
                for r in &patches {
                    for y in r.y..r.bottom() {
                        let left = y as usize * PITCH + r.x as usize;
                        let row = left..left + r.w as usize;
                        previous[row.clone()].copy_from_slice(&live[row]);
                    }
                }
                if let Some(k) = previous.iter().zip(&reference).position(|(a,b)|a!=b) {
                    panic!("uncovered pixel at step {i} {},{}", k%PITCH, k/PITCH);
                }
                if let Some(k) = live.iter().zip(&reference).position(|(a,b)|a!=b) {
                    panic!("client mismatch at step {i} {},{}", k%PITCH, k/PITCH);
                }
                assert!(live[..128*PITCH].iter().chain(live[524*PITCH..].iter()).all(|&x| x==CANARY));
                assert!(live.chunks_exact(PITCH).all(|row| row[488..].iter().all(|&x| x==CANARY)));
                checked += 1;
            }
            fast.draw(&p, old, &feed, n, true);
            full.draw(&p, None, &feed, n, false);
            let cut = n % 17 == 7 || n == 99 || n == 202;
            let front = visible;
            let before_cut = cut.then(|| monitors[front].clone());
            let pixels = fast.wm.compose_and_present(|damage, src, _| {
                let mut dev = Display { pages:&mut monitors, visible:&mut visible, src, cut };
                let parts = damage.rects().iter().map(|r| Patch(r.x,r.y,r.w,r.h));
                let next = chain.submit(parts, damage.pixels, &mut dev);
                assert_eq!(next.is_some(), !cut);
                if cut { 0 } else { damage.pixels }
            });
            if let Some(frozen) = before_cut {
                assert_eq!((pixels, visible), (0,front));
                assert!(monitors[visible] == frozen);
                assert_eq!(repeat, feed.repeats_picture());
                old = None;
                retried = true;
                failed += 1;
                continue;
            }
            assert!(pixels > 0);
            if retried { assert_eq!(pixels, SW*SH); }
            retried = false;
            if pixels < SW*SH { partial += 1; }
            assert!(visible != 0 && visible != front);
            visits[visible] += 1;
            let gold = full.wm.back_buffer();
            if let Some(err) = monitors[visible].iter().zip(gold).position(|(a,b)| a != b) {
                panic!("tick {i} mismatch at {},{} repeat {repeat} page {visible}",err%SW,err/SW);
            }
            good += 1;
            if repeat { reused += 1; }
            feed.presented(i,now+1);
            old = Some((frame,frame.position));
            last_frame = picture;
        }
        assert!(monitors[0].iter().all(|&x| x == 0x5a17f3cd));
        assert!(visits[1..].iter().all(|&n| n > 100));
        assert_eq!(held, [60,72,74]);
        assert!(stale.iter().all(|&n| n > 10));
        assert!(moved.iter().all(|&n| n > 0), "movement {moved:?}");
        assert!(classified > 130 && seen > 260 && center_holds > 0);
        assert!(good > 340 && failed >= 20 && good+failed == 375 && !retried);
        assert!(partial > 200 && reused > 90);
        println!("FRAMES format={name} accepted={good} interrupted={failed} repeats={reused} incremental={partial} pages={visits:?} pixels={}", (good as u64)*SW as u64*SH as u64);
        println!("PIPELINE steps=1500 classified={classified} displayed={seen} holds={held:?} stale={stale:?} motion={moved:?} blocked={center_holds}");
        fast.wm.dispose();
        full.wm.dispose();
        assert_eq!(checked, 1125);
        assert!(segmented > 100 && cached > 70);
        println!("PANEL_BANDS clients={checked} fresh={segmented} cached={cached} changed=64592 original=97600");
        println!("PANEL_VERIFIED");
    }
}

#[test]
fn servo_capture_requires_exact_opt_in_and_preserves_default() {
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
        (b"khz-v1".as_slice(), true),
        (b"khz-v1\0", true),
        (b"KHZ-v1", false),
        (b"khz-v2", false),
        (b"khz-v1X", false),
        (b"khz-v1\0\0", false),
        (b"", false),
    ] {
        for key in [
            "opt/aios.vision",
            "opt/aios.serv",
            "opt/aios.servo",
            "opt/aios.servo-x",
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
                robot_port::wants_servo(&mut f),
                key == "opt/aios.servo" && ok
            );
            assert!(!robot_port::wants_vision(&mut f));
            assert!(!robot_port::requested(&mut f));
            assert_eq!(robot_port::profile(&mut f), 0);
        }
    }
    assert!(!robot_port::servo());
    assert!(!robot_port::enabled() && !robot_port::vision() && robot_port::onboard() == 0);
}

mod camera_boot {
    use super::{classify, scene, vision_wire::*, WEIGHTS as MODEL};
    include!("classifier_preflight.rs");

    #[test]
    fn calibrated_startup_is_scratch_only() {
        let mut pixels = [u16::MAX; PIXELS];
        let mut expected = [0; PIXELS];
        scene::expose(&mut expected, None, 0, 0, 0, 0, 0);
        let mut calls = 0;
        assert!(classifier_ready(&mut pixels, |image| {
            if calls == 1 {
                for y in 20..44 {
                    expected[y * W + 36..y * W + 60].fill(rgb(24, 36, 9));
                }
            }
            assert_eq!(image, &expected);
            calls += 1;
            observe(image)
        }));
        assert_eq!(calls, 2);
        assert_eq!(pixels, [0; PIXELS]);
        assert_eq!(observe(&pixels).label, BLIND);
    }

    #[test]
    fn bad_calibration_and_false_clear_withhold_readiness() {
        for fault in 0..5 {
            let mut pixels = [0; PIXELS];
            let mut pass = 0;
            assert!(!classifier_ready(&mut pixels, |image| {
                pass += 1;
                let mut pred = observe(image);
                match (pass, fault) {
                    (1, 0) | (2, 1) => pred = Prediction::blind(),
                    (2, 2) => pred = Prediction { score: 100, ..Prediction::default() },
                    (2, 3) => pred.rect.x += 1,
                    (1, 4) => pred.score = 99,
                    _ => {}
                }
                pred
            }));
            assert_eq!(pass, 2);
            assert_eq!(pixels, [0; PIXELS]);
        }
    }
}

#[path = "../source/kernel/src/desktop/topbar.rs"]
pub mod topbar;
#[path = "../source/kernel/src/desktop/sysinfo.rs"]
pub mod sysinfo;

#[test]
fn retained_header_matches_full_camera_and_retries() {
    use aios_text_render::{PixelFormat, Surface};
    use robot_paint::{draw_for, Content};
    use std::cell::RefCell;
    use wm::{Compositor, Rect, ScreenInfo};
    let pages = Pages::new();
    let (cam, book) = (pages.camera(), pages.journal());
    let mut f = vision_feed::Feed::new().unwrap();
    let joint = parked_joint(8, ARM, 67911);
    f.service(cam, book, ARM, false, ARM, Some(&joint));
    let mut rgb = [0; PIXELS];
    let id = cam.newer(0, &mut rgb).unwrap();
    let pred = classify(&rgb, WEIGHTS);
    let reading = Reading { id, start:ARM + 12000, end:ARM + 223000, pred };
    let mut a = [0; vision_wire::WIDTH];
    a[0] = book.total() + 1;
    a[1..9].copy_from_slice(&reading.words());
    (a[9], a[10]) = limit(pred);
    a[11] = 9;
    a[12] = ARM + MS;
    book.push(&a);
    f.drain(book);
    f.select(book, 9, ARM + 2*MS);
    assert_eq!(f.view().unwrap().reading, reading);

    let mut p = robot_view::Panel::new();
    p.mock_open();
    p.native = true;
    p.gap = false;
    p.used = 1;
    p.current = Some(robot_packet::Frame { tick:9, position:68, goal:211,
        speed:20, age_ms:2, flags:0, net_age_ms:1 });
    p.history[0] = 68;
    let exact = Rect::new(14, 252, 488, 524);
    let band = Rect::new(0, 0, 488, 128);
    let now = ARM + 4*MS;
    let denied = |panel: &robot_view::Panel, r: Rect, feed: Option<(&vision_feed::Feed, u64)>| {
        assert_eq!(panel.stage_header(r, feed, |_| panic!("unexpected mark"),
            || panic!("unexpected paint")), None);
    };
    denied(&p, exact, Some((&f, now))); // selected but not yet transferred
    f.presented(9, ARM + 3*MS);
    assert!(f.repeats_picture());
    let live = Some((&f, now));
    denied(&p, exact, None);
    denied(&p, exact, Some((&f, id.ns - 1)));
    denied(&p, exact, Some((&f, id.ns + vision_wire::TTL)));
    for (w, h) in [(487,524),(489,524),(488,523),(488,525)] {
        denied(&p, Rect::new(14, 252, w, h), live);
    }
    p.native = false;
    denied(&p, exact, live);
    p.native = true;
    p.gap = true;
    denied(&p, exact, live);
    p.gap = false;
    p.used = 0;
    denied(&p, exact, live);
    p.used = 1;
    let frame = p.current.take();
    denied(&p, exact, live);
    p.current = frame;
    assert_eq!(p.stage_header(exact, live, |r| { assert_eq!(r, band); false },
        || panic!("damaged pixels without a mark")), Some(false));
    assert_eq!(p.stage_header(exact, live, |r| r == band, || false), Some(false));
    assert_eq!(p.stage_header(exact, Some((&f, id.ns + vision_wire::TTL - 1)),
        |r| r == band, || true), Some(true));

    let old = topbar::BarData::UNAVAILABLE;
    let data = topbar::BarData { uptime_secs:43210, cpu_online:3, cpu_total:4,
        mem_used_kb:345678, mem_total_kb:999999, clock:Some((12,0,10)) };
    let look = look::Look::DEFAULT;
    let full = |s: &mut Surface<'_>, b: &topbar::BarData| {
        sysinfo::paint(s, b, &look);
        assert!(draw_for(&p, s, Content::Camera(Some(&f))));
    };
    assert_eq!(sysinfo::WIDE_H, robot_view::BASE);
    assert!(sysinfo::gauge_y(2) + sysinfo::GAUGE_H <= 128);
    for fmt in [PixelFormat::GOP_BGR, PixelFormat::GOP_RGB, PixelFormat::Bgra8888] {
        const STRIDE: usize = 495;
        let mut img = vec![0x66228833; STRIDE*524 + 13];
        let mut expected = img.clone();
        for (w,h) in [(325,524),(488,127)] {
            assert!(!sysinfo::paint_header(&mut Surface::new(&mut img,w,h,STRIDE,fmt).unwrap(), &data, &look));
            assert!(img == expected);
        }
        full(&mut Surface::new(&mut img,488,524,STRIDE,fmt).unwrap(), &old);
        let prior = img.clone();
        full(&mut Surface::new(&mut expected,488,524,STRIDE,fmt).unwrap(), &data);
        assert_eq!(p.stage_header(exact, live, |r| r == band, ||
            sysinfo::paint_header(&mut Surface::new(&mut img,488,524,STRIDE,fmt).unwrap(),&data,&look)), Some(true));
        assert!(img != prior && img == expected);
        assert!(img[128*STRIDE..] == prior[128*STRIDE..]);
        for y in 0..524 {
            assert!(img[y*STRIDE+488..(y+1)*STRIDE].iter().all(|&v| v == 0x66228833));
        }
        let mut wm = Compositor::new(ScreenInfo::new(1280,800,fmt)).unwrap();
        let win = wm.create_window("Info", Rect::new(13,231,490,546)).unwrap();
        let client = wm.window_client_rect(win).unwrap();
        assert_eq!((client.w,client.h),(488,524));
        wm.with_window_surface(win, |s| full(s,&old)).unwrap();
        wm.damage_all();
        assert_eq!(wm.compose().pixels, 1280*800);
        let cell = RefCell::new(wm);
        assert_eq!(p.stage_header(client, live, |r| cell.borrow_mut().damage_window_rect(win,r),
            || cell.borrow_mut().with_window_surface(win, |s| sysinfo::paint_header(s,&data,&look)) == Some(true)), Some(true));
        let mut wm = cell.into_inner();
        assert_eq!(wm.compose().pixels,488*128);
        let retained = wm.back_buffer().to_vec();
        wm.with_window_surface(win, |s| full(s,&data)).unwrap();
        wm.damage_all();
        assert_eq!(wm.compose().pixels, 1280*800);
        assert!(retained == wm.back_buffer());
        wm.dispose();
    }
    assert!(f.repeats_picture());
    assert_eq!(f.view().unwrap().reading, reading);
}

#[test]
fn camera_credit_requires_uncovered_pixels() {
    use aios_text_render::{PixelFormat, Surface};
    use robot_paint::{draw_for, servo_damage_for, servo_draw_for, Content};
    use robot_view::CAMERA_BAND;
    use wm::{Compositor, Rect, ScreenInfo, WinId};

    // Check real client pixels underneath a front window. The transfer size
    // by itself is identical even if none of the observation reaches scanout.
    for fmt in [PixelFormat::GOP_BGR, PixelFormat::GOP_RGB, PixelFormat::Bgra8888] {
        let pages = Pages::new();
        let (cam, book) = (pages.camera(), pages.journal());
        let mut feed = vision_feed::Feed::new().unwrap();
        feed.service(cam, book, ARM, false, ARM, Some(&parked_joint(8, ARM, 67911)));
        let mut rgb = [0; PIXELS];
        let id = cam.newer(0, &mut rgb).unwrap();
        let pred = classify(&rgb, WEIGHTS);
        let reading = Reading { id, start: ARM + 12000, end: ARM + 223000, pred };
        let mut row = [0; vision_wire::WIDTH];
        row[0] = book.total() + 1;
        row[1..9].copy_from_slice(&reading.words());
        (row[9], row[10]) = limit(pred);
        row[11] = 9;
        row[12] = ARM + MS;
        book.push(&row);
        feed.drain(book);
        feed.select(book, 9, ARM + 2 * MS);
        assert_eq!(feed.view().unwrap().reading, reading);
        let mut p = robot_view::Panel::new();
        p.mock_open();
        p.native = true;
        p.used = 1;
        p.current = Some(robot_packet::Frame {
            tick: 9, position: 68, goal: 211, speed: 20, age_ms: 2, flags: 0, net_age_ms: 1,
        });
        p.history[0] = 68;
        let mut wm = Compositor::new(ScreenInfo::new(1280, 800, fmt)).unwrap();
        let frame = Rect::new(13, 231, 490, 546);
        let robot = wm.create_window("Robot", frame).unwrap();
        let cover = wm.create_window("Cover", frame).unwrap();
        wm.with_window_surface(cover, |s| s.clear(0xff608521)).unwrap();
        let client = wm.window_client_rect(robot).unwrap();
        let visible = |w: &Compositor| w.client_region_visible(robot, CAMERA_BAND);
        let send = |w: &mut Compositor| w.compose_and_present(|r, _, _| r.pixels);
        let mut now = ARM + 3 * MS;
        // Compare every pixel of the full image and all text against a fresh
        // render. Screen comparison also checks the exact overlay location.
        let band_pixels = |w: &mut Compositor, p: &robot_view::Panel,
                           f: &vision_feed::Feed, overlay: Option<(i32, i32, u32)>| {
            let mut full = vec![0u32; 488 * 524];
            let mut surface = Surface::new(&mut full, 488, 524, 488, fmt).unwrap();
            assert!(draw_for(p, &mut surface, Content::Camera(Some(f))));
            w.with_window_surface(robot, |s| {
                for j in CAMERA_BAND.y..CAMERA_BAND.bottom() {
                    let y = j as usize;
                    let row = s.row(y).unwrap();
                    assert_eq!(&row[16..488], &full[y * 488 + 16..(y + 1) * 488]);
                }
            }).unwrap();
            let mut overlaid = 0;
            for j in CAMERA_BAND.y..CAMERA_BAND.bottom() {
                for i in CAMERA_BAND.x..CAMERA_BAND.right() {
                    let (x, y) = (client.x + i, client.y + j);
                    let mut expected = full[j as usize * 488 + i as usize];
                    if let Some((_, _, pixel)) = overlay.filter(|&(a, b, _)| a == x && b == y) {
                        assert_ne!(pixel, expected);
                        expected = pixel;
                        overlaid += 1;
                    }
                    assert_eq!(w.back_buffer()[y as usize * 1280 + x as usize], expected,
                               "camera mismatch at {x},{y}");
                }
            }
            assert_eq!(overlaid, usize::from(overlay.is_some()));
        };
        wm.damage_all();
        assert_eq!(send(&mut wm), 1280 * 800);
        let before = wm.back_buffer().to_vec();
        assert_eq!(wm.with_window_surface(robot, |s| {
            draw_for(&p, s, Content::Camera(Some(&feed)))
        }), Some(true));
        assert!(wm.damage_window_rect(robot, Rect::new(0, 128, 488, 396)));
        assert_eq!(send(&mut wm), 488 * 396);
        assert!(wm.back_buffer() == &before[..]);
        assert!(!visible(&wm));
        assert!(!feed.present_panel(9, now, visible(&wm)));
        assert!(!feed.repeats_picture());
        assert!(feed.retained_picture());
        // Retention alone never authorizes a partial draw on a reset surface.
        let mode = Content::Camera(Some(&feed));
        let mut damage = Vec::new();
        assert!(servo_damage_for(&p, None, mode, |r| { damage.push(r); true }));
        assert_eq!(damage.as_slice(), &[Rect::new(0, 128, 488, 396)]);
        let mut reset = vec![0x62748137; 488 * 524];
        let mut reference = reset.clone();
        assert!(servo_draw_for(&p, &mut Surface::new(&mut reset, 488, 524, 488, fmt).unwrap(),
                                mode, None));
        assert!(draw_for(&p, &mut Surface::new(&mut reference, 488, 524, 488, fmt).unwrap(), mode));
        assert!(reset == reference && !feed.repeats_picture());
        assert!(wm.raise(robot));
        assert_eq!(wm.compose_and_present(|r, _, _| r.pixels - 1), 0);
        assert!(!feed.repeats_picture());
        assert_eq!(send(&mut wm), 1280 * 800);
        assert!(visible(&wm));
        band_pixels(&mut wm, &p, &feed, None);
        for y in client.y + 352..client.y + 480 {
            for x in client.x + 18..client.x + 210 {
                let i = y as usize * 1280 + x as usize;
                assert_eq!(wm.window_at(x, y), Some(robot));
                assert_ne!(wm.back_buffer()[i], before[i]);
            }
        }
        assert!(!feed.present_panel(9, ARM + MS, visible(&wm)));
        assert!(!feed.present_panel(9, id.ns + vision_wire::TTL, visible(&wm)));
        assert!(!feed.repeats_picture() && !feed.retained_picture());
        // Repaint the complete observation below a peer covering one pixel.
        let x = client.x + CAMERA_BAND.right();
        let y = client.y + CAMERA_BAND.bottom();
        // A non-focusing panel cannot cause the fallback whole-window focus
        // repaint. The covered pixel is inside the photo, away from both
        // always-changing text strips. Paint a color guaranteed to differ.
        let (px, py) = (client.x + 97, client.y + 401);
        let index = py as usize * 1280 + px as usize;
        let original = wm.back_buffer()[index];
        let ink = original ^ 0x000f55af;
        assert_eq!(wm.focused(), Some(cover));
        assert_eq!(wm.window_at(px, py), Some(robot));
        let edge = wm.create_window_with("Dot", Rect::new(px, py, 1, 1),
                                         wm::WindowKind::Panel).unwrap();
        wm.with_window_surface(edge, |s| s.clear(ink)).unwrap();
        assert_eq!(wm.focused(), Some(cover));
        assert_eq!(wm.window_at(px, py), Some(edge));
        let top = Some((x - 1, y - 1, wm::Theme::DEFAULT.border_focused.to_pixel(fmt)));
        let photo = Rect::new(18, 352, 192, 128);
        let mut first_area = 0usize;
        let mut kept_area = 0usize;
        for turn in 0..=8 {
            let mut next = p.current.unwrap();
            let prior = if turn == 0 { None } else { Some((next, p.history[0])) };
            next.tick += 1;
            next.age_ms += 1;
            p.current = Some(next);
            now += MS;
            feed.select(book, next.tick as u64, now - 1);
            let mode = Content::Camera(Some(&feed));
            let mut marked = Vec::new();
            assert!(servo_damage_for(&p, prior, mode, |r| {
                marked.push(r);
                wm.damage_window_rect(robot, r)
            }));
            let marked_area: usize = marked.iter().map(|r| r.w as usize * r.h as usize).sum();
            if turn == 0 {
                assert_eq!(marked.as_slice(), &[Rect::new(0, 128, 488, 396)]);
                first_area = marked_area;
            } else {
                assert!(marked.iter().all(|r| r.intersect(&photo).is_none()));
                assert!(marked_area < first_area / 4);
                kept_area += marked_area;
            }
            assert_eq!(wm.with_window_surface(robot, |s| servo_draw_for(&p, s, mode, prior)),
                       Some(true));
            assert!(send(&mut wm) > 0 && !visible(&wm));
            band_pixels(&mut wm, &p, &feed, Some((px, py, ink)));
            assert!(!feed.present_panel(next.tick as u64, now, visible(&wm)));
            assert!(feed.retained_picture() && !feed.repeats_picture());
        }
        println!("RETAINED_PANEL full={first_area} repeats=8 marked={kept_area} pixels={}",
                 CAMERA_BAND.w * CAMERA_BAND.h);
        assert!(wm.destroy_window(edge));
        assert_eq!(wm.focused(), Some(cover));
        assert_eq!(wm.window_at(px, py), Some(robot));
        assert_eq!(wm.back_buffer()[index], ink);
        // Only reveal damage can restore the photo pixel during this motion update.
        let mut next = p.current.unwrap();
        let prior = Some((next, p.history[0]));
        next.tick += 1;
        next.net_age_ms += 1;
        p.current = Some(next);
        now += MS;
        feed.select(book, next.tick as u64, now - 1);
        let mode = Content::Camera(Some(&feed));
        assert!(servo_damage_for(&p, prior, mode, |r| {
            assert!(r.intersect(&photo).is_none());
            wm.damage_window_rect(robot, r)
        }));
        assert_eq!(wm.with_window_surface(robot, |s| servo_draw_for(&p, s, mode, prior)), Some(true));
        let copied = wm.compose_and_present(|r, _, _| {
            let mut hits = 0;
            for part in r.rects() {
                if (part.x..part.x + part.w).contains(&(px as usize))
                    && (part.y..part.y + part.h).contains(&(py as usize))
                {
                    assert_eq!((part.w, part.h), (1, 1));
                    hits += 1;
                }
            }
            assert_eq!(hits, 1);
            r.pixels
        });
        assert!(copied > 0 && visible(&wm));
        assert_eq!(wm.back_buffer()[index], original);
        band_pixels(&mut wm, &p, &feed, None);
        let tick = next.tick as u64;
        assert!(feed.present_panel(tick, now, visible(&wm)));
        assert!(feed.repeats_picture());
        assert!(!feed.present_panel(tick, now + 1, visible(&wm)));
        assert_eq!(send(&mut wm), 0);
        // A single pixel of the peer frame (including its chrome) suffices.
        for (dx, dy, shown) in [(0, -1, true), (-1, 0, true), (-1, -1, false)] {
            let peer = wm.create_window("Edge", Rect::new(x + dx, y + dy, 120, 96)).unwrap();
            assert!(send(&mut wm) > 0);
            assert_eq!(visible(&wm), shown);
            assert_eq!(wm.window_at(x - 1, y - 1) == Some(robot), shown);
            band_pixels(&mut wm, &p, &feed, if shown { None } else { top });
            assert!(!feed.present_panel(tick, now + 2, shown));
            assert_eq!(feed.repeats_picture(), shown);
            assert!(wm.destroy_window(peer));
        }
        assert!(!feed.repeats_picture());
        assert!(send(&mut wm) > 0 && visible(&wm));
        // Re-exposing an already credited image cannot add a second receipt.
        assert!(!feed.present_panel(tick, now + 3, visible(&wm)));
        assert!(feed.repeats_picture());
        wm.set_cursor_visible(true);
        wm.set_pointer(x - 1, y - 1);
        assert!(send(&mut wm) > 0 && !visible(&wm));
        band_pixels(&mut wm, &p, &feed,
            Some((x - 1, y - 1, wm::Theme::DEFAULT.cursor_outline.to_pixel(fmt))));
        // Only a transparent corner of the sprite overlaps the camera band.
        wm.set_pointer(client.x + CAMERA_BAND.x - 11, y - 1);
        assert!(send(&mut wm) > 0 && visible(&wm));
        band_pixels(&mut wm, &p, &feed, None);
        let mut sprite = [[0u8; wm::CURSOR_W]; wm::CURSOR_H];
        sprite[wm::CURSOR_H - 1][wm::CURSOR_W - 1] = 2;
        assert!(wm.set_cursor_sprite(&sprite));
        assert!(wm.set_cursor_hotspot(2, 3));
        let (ox, oy) = (client.x + CAMERA_BAND.x, client.y + CAMERA_BAND.y);
        let a = ox + 3 - wm::CURSOR_W as i32;
        let b = oy + 4 - wm::CURSOR_H as i32;
        wm.set_pointer(a, b);
        assert!(send(&mut wm) > 0 && !visible(&wm));
        band_pixels(&mut wm, &p, &feed, Some((ox, oy, wm::Theme::DEFAULT.cursor_fill.to_pixel(fmt))));
        wm.set_pointer(a, b - 1);
        assert!(send(&mut wm) > 0 && visible(&wm));
        band_pixels(&mut wm, &p, &feed, None);
        wm.set_cursor_visible(false);
        assert!(!wm.client_region_visible(WinId::INVALID, CAMERA_BAND));
        for bad in [
            Rect::new(0, 0, 0, 1), Rect::new(0, 0, 1, 0),
            Rect::new(-1, 0, 1, 1), Rect::new(0, 0, u32::MAX, 1),
            Rect::new(i32::MAX, i32::MAX, 2, 2), Rect::new(487, 523, 2, 2),
        ] {
            assert!(!wm.client_region_visible(robot, bad));
        }
        // A clipped client still accepts the damage mark. Other damage can
        // make the transfer positive even when this entire band is offscreen.
        for (x, y) in [(-18, 231), (792, 231), (13, 267), (13, 500), (13, -354)] {
            let edge = wm.create_window("Clipped", Rect::new(x, y, 490, 546)).unwrap();
            assert!(wm.damage_window_rect(edge, CAMERA_BAND));
            assert!(wm.damage_window(cover));
            assert!(send(&mut wm) > 0);
            assert!(!wm.client_region_visible(edge, CAMERA_BAND));
            assert!(wm.destroy_window(edge));
        }
        assert!(wm.destroy_window(robot));
        assert!(!visible(&wm));
        wm.dispose();
    }
}
