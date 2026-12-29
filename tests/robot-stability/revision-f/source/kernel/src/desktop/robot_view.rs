//! One session-owned read-only display subscription. No allocation or
//! lock. Timeouts and credits are independent of the text assistant.
use super::{
    robot_packet as wire, robot_paint,
    robot_port::{self, Link},
};
use aios_text_render::Surface;

// Complete observation from the frame ID to the bottom of the detail
// line, including the 192 by 128 image, classification and speed cap.
#[cfg(any(test, target_os = "uefi"))]
pub const CAMERA_BAND: super::wm::Rect = super::wm::Rect::new(16, 332, 472, 181);
pub(super) const ONE_SCREEN: usize = 112;
pub(super) const BASE: usize = 128;
pub(super) const WIDTH: usize = 488;
pub(super) const HEIGHT: usize = 524;
type FrameRect = (i32, i32, u32, u32);
pub(super) fn fits(rect: FrameRect, width: usize, height: usize) -> bool {
    let (x, y, w, _) = rect;
    width >= 1024
        && x >= 0
        && y >= 0
        && w == 490
        && x as usize + w as usize <= width
        && y as usize + HEIGHT + 22 + 12 <= height
}
pub(super) struct Panel {
    active: bool,
    pub(super) native: bool,
    #[cfg(target_os = "uefi")]
    pub(super) lab: super::onboard::Lab,
    opened: bool,
    ready: bool,
    lease: u32,
    sent: Option<u64>,
    progress: Option<u64>,
    from: u32,
    receipt: bool,
    bytes: [u8; wire::BYTES],
    len: usize,
    pub(super) current: Option<wire::Frame>,
    pub(super) history: [u16; ONE_SCREEN],
    pub(super) used: usize,
    pub(super) gap: bool,
    dirty: bool,
    waiting_paint: bool,
}
impl Panel {
    pub(super) const fn new() -> Self {
        Self {
            active: false,
            native: false,
            #[cfg(target_os = "uefi")]
            lab: super::onboard::Lab::new(),
            opened: false,
            ready: false,
            lease: 0,
            sent: None,
            progress: None,
            from: 0,
            receipt: false,
            bytes: [0; wire::BYTES],
            len: 0,
            current: None,
            history: [0; ONE_SCREEN],
            used: 0,
            gap: false,
            dirty: false,
            waiting_paint: false,
        }
    }
    pub(super) fn attach(&mut self, rect: FrameRect, width: usize, height: usize) -> FrameRect {
        *self = Self::new();
        if robot_port::enabled() && fits(rect, width, height) {
            self.active = true;
            self.native = robot_port::onboard() != 0;
            (rect.0, rect.1, rect.2, (HEIGHT + 22) as u32)
        } else {
            rect
        }
    }
    pub(super) fn draw(&self, surface: &mut Surface<'_>) -> bool {
        self.active && robot_paint::draw(self, surface)
    }
    fn retry(&mut self) {
        self.len = 0;
        self.sent = None;
        self.receipt = false;
        self.waiting_paint = false;
        if !self.gap {
            self.gap = true;
            self.used = 0;
            self.dirty = true;
        }
    }
    fn request(&mut self, link: &mut impl Link, at: u64) {
        if self.sent.is_none() {
            let next = (self.lease + 1) & wire::TAG_MASK;
            if link.post(&wire::ack(wire::token(self.from, next), self.receipt)) {
                self.lease = next;
                self.sent = Some(at);
                self.receipt = false;
            }
        }
    }
    fn accept(&mut self, frame: wire::Frame) {
        self.current = Some(frame);
        self.gap = false;
        self.dirty = true;
        self.waiting_paint = true;
        if self.used == ONE_SCREEN {
            self.history.copy_within(1.., 0);
        } else {
            self.used += 1;
        }
        self.history[self.used - 1] = frame.position;
    }
    /// Read at most two FIFO lengths. A corrupted prefix including a
    /// second start byte is recoverable. A response from a timed-out
    /// request is rejected when the credit rotates.
    fn receive(&mut self, link: &mut impl Link) {
        for _ in 0..wire::BYTES * 2 {
            let Some(byte) = link.read() else { break };
            if self.len == 0 && byte != wire::START {
                continue;
            }
            self.bytes[self.len] = byte;
            self.len += 1;
            if self.len != wire::BYTES {
                continue;
            }
            self.len = 0;
            if let Some(mut frame) = wire::Frame::parse(&self.bytes) {
                let (tick, tag) = wire::parts(frame.tick);
                if tag == self.lease && tick > self.from {
                    frame.tick = tick;
                    self.accept(frame);
                    break;
                }
            } else if let Some(k) = self.bytes[1..].iter().position(|&b| b == wire::START) {
                self.bytes.copy_within(k + 1.., 0);
                self.len = wire::BYTES - 1 - k;
            }
        }
    }
    /// Only the single BSP desktop thread calls these functions.
    pub(super) fn poll(&mut self, link: &mut impl Link, now: u64, hz: u64) -> bool {
        if !self.active {
            return false;
        }
        if !self.opened {
            self.opened = true;
            self.ready = hz != 0 && link.prepare();
            if !self.ready {
                self.retry()
            }
        }
        if !self.ready {
            return self.dirty;
        }
        if hz == 0 {
            self.retry();
            return self.dirty;
        }
        let last = *self.progress.get_or_insert(now);
        if now.wrapping_sub(self.sent.unwrap_or(last)) >= (hz / 10).max(1) {
            self.progress = Some(now);
            self.retry()
        }
        self.request(link, now);
        if self.sent.is_some() && !self.waiting_paint {
            self.receive(link);
        }
        self.dirty
    }
    /// Credit is released only after paint, damage and a complete
    /// compositor transfer. Refusal leaves this same frame pending.
    pub(super) fn presented(
        &mut self,
        link: &mut impl Link,
        painted: bool,
        transferred: usize,
        now: u64,
        #[cfg(target_os = "uefi")] window: super::wm::WinId,
    ) {
        if self.dirty && painted && transferred > 0 {
            self.dirty = false;
            if self.native {
                #[cfg(target_os = "uefi")]
                if self.waiting_paint {
                    self.lab.presented(transferred, window);
                }
                self.waiting_paint = false;
                return;
            }
            if self.waiting_paint {
                let Some(frame) = self.current else {
                    self.retry();
                    return;
                };
                self.from = frame.tick;
                self.progress = Some(now);
                self.waiting_paint = false;
                self.receipt = true;
                self.sent = None;
                self.request(link, now)
            }
        }
    }

    #[cfg(target_os = "uefi")]
    pub(super) fn prepare(&mut self) {
        if self.active && self.native {
            self.lab.prepare(robot_port::onboard() == 1);
        }
    }

    // Capture only the clean, acknowledged baseline. A rejected paint or
    // transfer leaves dirty set, so the next attempt covers the whole panel
    // even if a newer observation has superseded the pending frame.
    #[cfg(any(test, target_os = "uefi"))]
    fn baseline(&self) -> Option<(wire::Frame, u16)> {
        if self.native && self.active && !self.gap && !self.dirty && self.used != 0 {
            Some((self.current?, self.history[0]))
        } else {
            None
        }
    }

    // None requests the usual full repaint. Some(false) keeps the header
    // dirty for a retry, with no credit for an unpresented frame.
    #[cfg(any(test, target_os = "uefi"))]
    pub(super) fn stage_header(
        &self,
        client: super::wm::Rect,
        live: Option<(&super::vision_feed::Feed, u64)>,
        mark: impl FnOnce(super::wm::Rect) -> bool,
        paint: impl FnOnce() -> bool,
    ) -> Option<bool> {
        if client.w != WIDTH as u32 || client.h != HEIGHT as u32 || self.waiting_paint {
            return None;
        }
        self.baseline()?;
        let (feed, now) = live?;
        if !feed.repeats_picture() || !feed.view()?.reading.id.unexpired(now) {
            return None;
        }
        let band = super::wm::Rect::new(0, 0, WIDTH as u32, BASE as u32);
        Some(mark(band) && paint())
    }

    // Stage every region before touching the client. If any region is
    // refused, even a later compositor pass only sees the previous pixels.
    #[cfg(any(test, target_os = "uefi"))]
    fn stage(
        &self,
        prior: Option<(wire::Frame, u16)>,
        mark: impl FnMut(super::wm::Rect) -> bool,
        draw: impl FnOnce() -> bool,
    ) -> bool {
        robot_paint::damage(self, prior, mark) && draw()
    }

    #[cfg(target_os = "uefi")]
    pub(super) fn service(&mut self, window: super::wm::WinId, now: u64) -> bool {
        if !self.active {
            return false;
        }
        let previous = self.baseline();
        let dirty = if self.native {
            let (fresh, expired) = self.lab.service(robot_port::onboard() == 1);
            if expired {
                self.retry();
            } else if let Some(frame) = fresh {
                self.accept(frame);
            }
            self.dirty
        } else {
            let hz = crate::arch::x86_64::apic::tsc_hz();
            self.poll(&mut robot_port::Com3, now, hz)
        };
        let painted = dirty
            && self.stage(
                previous,
                |rect| super::wm::damage_window_rect(window, rect),
                || super::wm::with_window_surface(window, |s| {
                    self.active && robot_paint::refresh(self, s, previous)
                }) == Some(true),
            );
        if self.native {
            // Always invalidate the live line on loss, including a refused
            // primary transfer. Never use an earlier frame to fill a gap.
            let sample = self.current.filter(|_| !self.gap && (!dirty || painted));
            super::assistant_window::show_motion(sample, dirty);
        }
        painted
    }

    #[cfg(test)]
    pub(super) fn mock_open(&mut self) {
        self.active = true;
    }
}

#[cfg(test)]
mod native_damage_tests {
    use super::super::wm::{Compositor, Rect, ScreenInfo};
    use super::*;
    use aios_text_render::PixelFormat;
    use alloc::{vec, vec::Vec};

    struct Offline;
    impl Link for Offline {
        fn prepare(&mut self) -> bool {
            panic!("unexpected port open")
        }
        fn post(&mut self, _: &[u8; wire::ACK_BYTES]) -> bool {
            panic!("unexpected serial receipt")
        }
        fn read(&mut self) -> Option<u8> {
            panic!("unexpected read")
        }
    }
    fn panel() -> Panel {
        let mut p = Panel::new();
        p.mock_open();
        p.native = true;
        p
    }
    fn sample(n: u32) -> wire::Frame {
        let r = n.wrapping_mul(2654435761);
        wire::Frame {
            tick: n,
            position: match n % 17 {
                0 => 0,
                1 => 500,
                _ => (r % 501) as u16,
            },
            goal: [0, 500, 1, 450, 50, 195][n as usize % 6],
            speed: [-200, -1, 0, 1, 200][(n / 2) as usize % 5],
            age_ms: [0, 1, 9, 10, 40, 41, 99, 100, 101, 254, 255][n as usize % 11],
            net_age_ms: (r >> 21) as u8,
            flags: ((n % 8) << 2 | ((n / 8) % 4)) as u8,
        }
    }
    const WHOLE: Rect = Rect::new(0, 128, 488, 396);
    fn plan(p: &Panel, old: Option<(wire::Frame, u16)>) -> Vec<Rect> {
        let mut v = Vec::new();
        assert!(robot_paint::damage(p, old, |area| {
            v.push(area);
            true
        }));
        assert!(!v.is_empty() && v.len() <= 13);
        assert!(v.iter().all(|x| x.w > 0
            && x.h > 0
            && x.x >= 0
            && x.y >= 128
            && x.right() <= 488
            && x.bottom() <= 524));
        v
    }
    #[test]
    fn cannot_advance_baseline_across_an_unpresented_surface() {
        let mut p = panel();
        assert!(p.baseline().is_none());
        p.accept(sample(1));
        assert_eq!(plan(&p, None), [WHOLE]);
        assert_eq!(p.stage_header(Rect::new(0, 0, 488, 524), None,
            |_| panic!("unconfirmed header damage"), || panic!("unconfirmed paint")), None);
        p.presented(&mut Offline, true, 1, 0);
        let base = p.baseline().unwrap();
        p.accept(sample(2));
        let areas = plan(&p, Some(base));
        for stop in 1..=areas.len() {
            let mut called = 0;
            assert!(!robot_paint::damage(&p, Some(base), |r| {
                assert_eq!(r, areas[called]);
                called += 1;
                called < stop
            }));
            assert_eq!(called, stop);
        }
        p.presented(&mut Offline, false, 200, 0);
        assert!(p.dirty && p.baseline().is_none());
        p.accept(sample(3)); // supersedes the unpresented surface
        p.presented(&mut Offline, true, 0, 0);
        assert!(p.dirty && p.baseline().is_none());
        assert_eq!(plan(&p, p.baseline()), [WHOLE]);
        p.presented(&mut Offline, true, 17, 0);
        assert!(p.baseline().is_some());
        let b = p.baseline();
        p.retry();
        assert_eq!(plan(&p, b), [WHOLE]);
        p.presented(&mut Offline, true, 1, 0);
        assert!(p.baseline().is_none());
        p.accept(sample(4));
        assert_eq!(plan(&p, None), [WHOLE]);
        p.presented(&mut Offline, true, 1, 0);
        assert_eq!(plan(&p, p.baseline()), [WHOLE]); // same tick
        p.native = false;
        assert!(p.baseline().is_none());
        assert_eq!(plan(&p, b), [WHOLE]);
    }

    #[test]
    fn a_refused_later_mark_cannot_expose_a_partial_new_client() {
        use core::cell::RefCell;
        let mut wm = Compositor::new(ScreenInfo::new(640, 580, PixelFormat::GOP_BGR)).unwrap();
        let win = wm
            .create_window("System info", Rect::new(12, 12, 490, 546))
            .unwrap();
        let mut p = panel();
        p.accept(sample(1));
        assert_eq!(wm.with_window_surface(win, |s| p.draw(s)), Some(true));
        wm.damage_all();
        wm.compose();
        let original = wm.back_buffer().to_vec();
        p.presented(&mut Offline, true, 1, 0);
        let prior = p.baseline();
        p.accept(sample(2));
        let expected = plan(&p, prior);
        assert!(expected.len() >= 5);
        let wm = RefCell::new(wm);
        for i in 0..=expected.len() {
            let mut count = 0;
            let mut wrote = false;
            let result = p.stage(
                prior,
                |r| {
                    let ok = count < i;
                    count += 1;
                    ok && wm.borrow_mut().damage_window_rect(win, r)
                },
                || {
                    wrote = true;
                    if i == expected.len() {
                        return false;
                    } // refused surface borrow
                    wm.borrow_mut().with_window_surface(win, |s| p.draw(s)) == Some(true)
                },
            );
            assert!(!result && wrote == (i == expected.len()));
            assert_eq!(count, (i + 1).min(expected.len()));
            let partial = wm.borrow_mut().compose_and_present(|r, _, _| r.pixels);
            p.presented(&mut Offline, result, partial, 0);
            assert!(p.dirty && p.baseline().is_none());
            assert!(wm.borrow().back_buffer() == &original[..]);
        }
        let retry = p.baseline();
        assert!(p.stage(
            retry,
            |r| {
                assert_eq!(r, WHOLE);
                wm.borrow_mut().damage_window_rect(win, r)
            },
            || wm.borrow_mut().with_window_surface(win, |s| p.draw(s)) == Some(true)
        ));
        let n = wm.borrow_mut().compose_and_present(|r, _, _| r.pixels);
        assert_eq!(n, 488 * 396);
        p.presented(&mut Offline, true, n, 0);
        assert!(!p.dirty && p.baseline().unwrap().0 == sample(2));
        assert!(wm.borrow().back_buffer() != &original[..]);
    }

    fn pixels(p: &Panel, format: PixelFormat) -> Vec<u32> {
        let mut v = vec![0xc001feed; 502 * 530 + 19];
        let mut s = Surface::new(&mut v, 493, 530, 502, format).unwrap();
        assert!(p.draw(&mut s));
        v
    }

    #[test]
    fn both_ends_preserve_adjacent_pixels_on_a_wide_surface() {
        for fmt in [
            PixelFormat::GOP_BGR,
            PixelFormat::GOP_RGB,
            PixelFormat::Bgra8888,
        ] {
            let mut p = panel();
            for (i, (position, speed)) in [(500, 200), (0, -200), (500, -200), (0, 200)]
                .into_iter()
                .enumerate()
            {
                let before = p.baseline();
                let mut next = sample(i as u32 + 5);
                next.position = position;
                next.speed = speed;
                p.accept(next);
                let _ = plan(&p, before);
                let wide = pixels(&p, fmt);
                let mut exact = vec![0xc001feed; 488 * 524];
                assert!(p.draw(&mut Surface::new(&mut exact, 488, 524, 488, fmt).unwrap()));
                for y in 0..524 {
                    assert_eq!(
                        &wide[y * 502..y * 502 + 488],
                        &exact[y * 488..(y + 1) * 488]
                    );
                    assert!(wide[y * 502 + 488..(y + 1) * 502]
                        .iter()
                        .all(|&v| v == 0xc001feed));
                }
                assert!(wide[524 * 502..].iter().all(|&v| v == 0xc001feed));
                p.presented(&mut Offline, true, 1, 0);
            }
        }
    }
    #[test]
    fn covered_pixels_match_full_draw_including_oldest_graph_point_and_ink() {
        for f in [
            PixelFormat::GOP_BGR,
            PixelFormat::GOP_RGB,
            PixelFormat::Bgra8888,
        ] {
            let mut p = panel();
            let mut shown = pixels(&p, f);
            let mut total = 0;
            let mut count = 0;
            for n in 1..=440u32 {
                let old = p.baseline();
                let mut next = sample(n);
                // Change one field at a time, including color-only changes.
                if (2..=94).contains(&n) {
                    let x = p.current.unwrap();
                    let mut a = x;
                    match n % 9 {
                        0 => a.position = next.position,
                        1 => a.goal = next.goal,
                        2 => a.speed = next.speed,
                        3 => a.flags ^= wire::HOLD,
                        4 => a.flags ^= wire::VETO,
                        5 => a.flags ^= 4,
                        6 => a.age_ms = next.age_ms,
                        7 => a.net_age_ms = next.net_age_ms,
                        _ => (),
                    }
                    a.tick = n;
                    next = a;
                }
                if (95..=209).contains(&n) {
                    next.position = if n == 95 { 500 } else { 0 }; // erased at the left edge on scroll
                    next.speed = -200;
                }
                if n == 439 {
                    next.tick = wire::TICK_MASK;
                }
                if n == 440 {
                    next.tick = u32::MAX;
                }
                if n == 94 || n == 324 {
                    p.retry()
                } else {
                    p.accept(next)
                }
                let expected = pixels(&p, f);
                let rects = plan(&p, old);
                let mut pixels = 0usize;
                for r in rects {
                    pixels += r.w as usize * r.h as usize;
                    for y in r.y..r.bottom() {
                        let z = y as usize * 502 + r.x as usize;
                        shown[z..z + r.w as usize].copy_from_slice(&expected[z..z + r.w as usize]);
                    }
                }
                assert!(pixels <= 488 * 396);
                if old.is_some() && !p.gap {
                    assert!(pixels < 70_000);
                    total += pixels;
                    count += 1;
                }
                if let Some(at) = shown.iter().zip(&expected).position(|(a, b)| a != b) {
                    panic!("missed ({},{}) at frame {}", at % 502, at / 502, n);
                }
                p.presented(&mut Offline, true, pixels, 0);
            }
            assert!(count >= 430 && total / count < 55_000);
        }
    }
    #[test]
    fn actual_compositor_preserves_occlusion_cursor_retry_and_visible_pixels() {
        for f in [
            PixelFormat::GOP_BGR,
            PixelFormat::GOP_RGB,
            PixelFormat::Bgra8888,
        ] {
            let mut wm = Compositor::new(ScreenInfo::new(640, 580, f)).unwrap();
            let win = wm
                .create_window("System info", Rect::new(12, 12, 490, 546))
                .unwrap();
            let cover = wm
                .create_window("Notes", Rect::new(144, 206, 132, 165))
                .unwrap();
            assert!(wm
                .with_window_surface(cover, |s| s.clear(0xff1a2255))
                .is_some());
            wm.set_cursor_visible(true);
            let mut p = panel();
            let mut shown = vec![0; 640 * 580];
            let mut small = 0;
            let mut compared = 0;
            for n in 1..=144 {
                if n % 13 == 0 {
                    let _ = wm.set_pointer(32 + (n * 35 % 400) as i32, 209 + (n * 13 % 305) as i32);
                }
                if n % 24 == 0 {
                    assert!(wm.raise(if n % 48 == 0 { cover } else { win }));
                }
                let old = p.baseline();
                if n == 62 {
                    p.retry()
                } else {
                    p.accept(sample(n));
                }
                assert_eq!(wm.with_window_surface(win, |s| p.draw(s)), Some(true));
                assert!(robot_paint::damage(&p, old, |region| wm.damage_window_rect(win, region)));
                let fail = n == 28 || n == 99;
                let actual = wm.compose_and_present(|r, b, _| {
                    for area in r.rects() {
                        for y in area.y..area.y + area.h {
                            let i = y * 640 + area.x;
                            shown[i..i + area.w].copy_from_slice(&b[i..i + area.w]);
                        }
                        if fail {
                            return r.pixels - 1;
                        }
                    }
                    r.pixels
                });
                p.presented(&mut Offline, true, actual, 0);
                if fail {
                    assert_eq!(actual, 0);
                    assert!(p.baseline().is_none());
                    continue;
                }
                assert!(actual > 0);
                if n == 29 || n == 100 {
                    assert_eq!(actual, 640 * 580);
                }
                if actual < 70_000 {
                    small += 1;
                }
                // The full recomposition, including the foreground window,
                // checks pixels omitted from the partial transfer.
                wm.damage_all();
                assert_eq!(wm.compose().pixels, 640 * 580);
                assert!(
                    wm.back_buffer() == &shown[..],
                    "compositor mismatch at {}",
                    n
                );
                compared += 1;
            }
            assert_eq!(compared, 142);
            assert!(small > 120);
        }
    }
}
