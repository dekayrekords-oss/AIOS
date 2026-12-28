//! A read-only view of one simulated prismatic joint. Every value in a
//! paint comes from one validated frame. The trace is in display samples.
use super::look::{draw_text, Rgb, TextBuf};
use super::robot_packet::{self as wire, Frame};
use super::robot_view::{Panel, BASE, HEIGHT, ONE_SCREEN, WIDTH};
use aios_text_render::Surface;
const BG: Rgb = Rgb::rgb(12, 22, 34);
const EDGE: Rgb = Rgb::rgb(34, 54, 75);
const GRID: Rgb = Rgb::rgb(24, 40, 57);
const SOFT: Rgb = Rgb::rgb(160, 181, 203);
const TEXT: Rgb = Rgb::rgb(232, 243, 253);
const MINT: Rgb = Rgb::rgb(75, 226, 191);
const BLUE: Rgb = Rgb::rgb(92, 183, 255);
const GOLD: Rgb = Rgb::rgb(255, 197, 100);
const QUIET: Rgb = Rgb::rgb(95, 122, 149);
fn block(s: &mut Surface<'_>, x: usize, y: usize, w: usize, h: usize, c: Rgb) {
    s.fill_rect(x, y, w, h, c.to_pixel(s.format()));
}
fn label(s: &mut Surface<'_>, x: usize, y: usize, t: &str, c: Rgb) {
    draw_text(s, x, y, t, c, 1)
}
fn value(s: &mut Surface<'_>, x: usize, y: usize, t: &str, c: Rgb) {
    draw_text(s, x, y, t, c, 2)
}
fn number(n: i32, unit: &str) -> TextBuf<32> {
    let mut t = TextBuf::new();
    if n < 0 {
        t.push_byte(b'-');
    }
    t.push_dec(n.unsigned_abs() as u64);
    t.push_str(unit);
    t
}
fn rail(mm: u16) -> usize {
    34 + (mm as usize * 420 + 250) / 500
}
fn dot(s: &mut Surface<'_>, x: usize, y: usize, c: Rgb) {
    block(s, x - 3, y - 5, 7, 11, c);
    block(s, x - 5, y - 3, 11, 7, c)
}
fn carriage(s: &mut Surface<'_>, f: Frame, ink: Rgb) {
    let x = rail(f.position);
    let target = rail(f.goal);
    // Independent goal mark and the carriage's actual position.
    if f.goal != 0 {
        for i in 0..8 {
            block(s, target - 1, 194 + i * 7, 2, 4, GOLD)
        }
        for i in 0..6 {
            block(s, target - 5 + i, 189 + i, 11 - 2 * i, 1, GOLD)
        }
    }
    block(s, x - 23, 220, 46, 11, ink);
    block(s, x - 16, 207, 32, 13, ink);
    block(s, x - 12, 210, 24, 9, BG);
    for a in [x - 7, x + 7] {
        block(s, a - 2, 213, 4, 4, ink)
    }
    block(s, x - 1, 200, 2, 7, ink);
    block(s, x - 3, 197, 6, 5, ink);
    for a in [x - 14, x + 14] {
        dot(s, a, 232, BG);
        block(s, a - 3, 229, 7, 7, ink);
        block(s, a - 1, 231, 3, 3, EDGE)
    }
    if f.speed != 0 {
        let right = f.speed > 0;
        for i in 0..6 {
            let head = if right { x + 27 + i } else { x - 29 - i };
            // A wider backing surface can include pixels outside this panel.
            let width = WIDTH.saturating_sub(head).min(3);
            block(s, head, 210 + i, width, 2, ink);
            block(s, head, 220 - i, width, 2, ink)
        }
    }
}
fn plot_y(mm: u16) -> usize {
    412 - (mm as usize * 59 + 250) / 500
}
fn graph(s: &mut Surface<'_>, p: &Panel) {
    block(s, 18, 350, 452, 66, GRID);
    for y in [352, 382, 413] {
        block(s, 18, y, 452, 1, EDGE)
    }
    for x in (20..470).step_by(56) {
        block(s, x, 350, 1, 66, EDGE)
    }
    let mut old = None;
    for (i, &v) in p.history[..p.used].iter().enumerate() {
        let x = 20 + 4 * (ONE_SCREEN - p.used + i);
        let y = plot_y(v);
        let last = old.unwrap_or(y);
        block(s, x, y.min(last), 4, y.abs_diff(last) + 2, BLUE);
        old = Some(y);
    }
    if let Some(y) = old {
        block(s, 463, y - 2, 6, 6, TEXT)
    }
}
// On the native slide, expose signed motion as words. The goal and actual
// direction can disagree while the cart brakes. Never infer motion from a
// target, from the last chat response, or from a prior paint.
fn live_state(f: Option<Frame>) -> (&'static str, Rgb) {
    match f {
        None => ("NO FEED", GOLD),
        Some(v) if v.hold() => ("HOLD", GOLD),
        Some(v) if v.flags & wire::VETO != 0 => ("LIMIT", GOLD),
        Some(v) if v.speed < 0 => ("LIVE LEFT", MINT),
        Some(v) if v.speed > 0 => ("LIVE RIGHT", MINT),
        Some(_) => ("AT REST", MINT),
    }
}

// The history graph and the camera share a frame and a client surface.
// A missing active feed must render a gap, never the history graph.
#[derive(Clone, Copy)]
pub(super) enum Content<'a> {
    History,
    Camera(Option<&'a super::vision_feed::Feed>),
}

fn content(_panel: &Panel) -> Content<'_> {
    #[cfg(target_os = "uefi")]
    if super::robot_port::vision() {
        return Content::Camera(_panel.lab.vision());
    }
    Content::History
}

// Ordinary clients still draw the complete surface. Restrict only composition and
// framebuffer writes, after one accepted observation on a clean native panel.
// The previous graph differs by one shift and at most one dropped sample.
#[cfg(any(test, target_os = "uefi"))]
pub(super) fn damage(
    panel: &Panel,
    prior: Option<(Frame, u16)>,
    mark: impl FnMut(super::wm::Rect) -> bool,
) -> bool {
    if super::robot_port::servo() {
        return servo_damage_for(panel, prior, content(panel), mark);
    }
    damage_for(panel, prior, content(panel), mark)
}

// Retain ordinary camera semantics for every other profile. Split only
// the exact fresh-photo request. A missing baseline, loss, stale image,
// or failed earlier presentation still gets the original recovery area.
pub(super) fn servo_damage_for(
    panel: &Panel,
    prior: Option<(Frame, u16)>,
    mode: Content<'_>,
    mut mark: impl FnMut(super::wm::Rect) -> bool,
) -> bool {
    use super::wm::Rect;
    let sensor = Rect::new(0, 324, WIDTH as u32, (HEIGHT - 324) as u32);
    damage_for(panel, prior, mode, |r| {
        if r != sensor || !matches!(mode, Content::Camera(Some(f)) if f.view().is_some()) {
            return mark(r);
        }
        // Clear the entire image including old brackets, then the frame
        // ID (18 cells), all right-hand readouts and the full live footer.
        // The rule and permanent headings are unchanged. At most four
        // camera and eight motion regions are staged before drawing.
        mark(Rect::new(16, 350, 196, 132))
            && mark(Rect::new(326, 332, 144, 8))
            && mark(Rect::new(230, 354, (WIDTH - 230) as u32, 120))
            && mark(Rect::new(16, 499, (WIDTH - 16) as u32, 14))
    })
}

pub(super) fn damage_for(
    panel: &Panel,
    prior: Option<(Frame, u16)>,
    mode: Content<'_>,
    mut mark: impl FnMut(super::wm::Rect) -> bool,
) -> bool {
    use super::wm::Rect;
    let full = Rect::new(0, BASE as i32, WIDTH as u32, (HEIGHT - BASE) as u32);
    let (Some((old, first)), Some(new)) = (prior, panel.current) else {
        return mark(full);
    };
    if !panel.native || panel.gap || panel.used == 0 || new.tick <= old.tick {
        return mark(full);
    }
    let mut area = |x: usize, y: usize, w: usize, h: usize| {
        mark(Rect::new(x as i32, y as i32, w as u32, h as u32))
    };
    // Queue the large camera transfer first. The position and speed below
    // now immediately precede the assistant's motion line. Pixels still
    // transfer sequentially, without claiming an atomic display swap.
    if let Content::Camera(feed) = mode {
        let ok = if feed.is_some_and(|v| v.repeats_picture()) {
            // Only the age line and the ROS/M1/chat readout can change
            // within the same fresh, already displayed camera receipt.
            area(228, 418, WIDTH - 228, 14) && area(16, 499, WIDTH - 16, 14)
        } else {
            area(0, 324, WIDTH, HEIGHT - 324)
        };
        if !ok {
            return false;
        }
    }
    // Clear the old direction word and the dot even when only the ink changes.
    let status = live_state(Some(old)) != live_state(Some(new));
    if status && !area(280, 142, 196, 22) {
        return false;
    }
    if old.position != new.position || old.speed.signum() != new.speed.signum() || status {
        let a = rail(old.position);
        let b = rail(new.position);
        // Arrowheads can extend 34 pixels in either direction.
        let left = a.min(b) - 34;
        let right = (a.max(b) + 35).min(WIDTH);
        if a.abs_diff(b) <= 69 {
            if !area(left, 197, right - left, 41) {
                return false;
            }
        } else {
            // A large jump has no ink between the old and new carriages.
            if !area(left, 197, 69, 41) || !area(a.max(b) - 34, 197, right - (a.max(b) - 34), 41) {
                return false;
            }
        }
    }
    if old.goal != new.goal {
        for mm in [old.goal, new.goal] {
            if mm != 0 && !area(rail(mm) - 5, 189, 11, 58) {
                return false;
            }
        }
    }
    for (x, changed) in [
        (18, old.position != new.position),
        (178, status || old.speed != new.speed),
        (338, old.goal != new.goal),
    ] {
        if changed && !area(x, 296, 72, 20) {
            return false;
        }
    }
    if matches!(mode, Content::Camera(_)) {
        return true;
    }
    // Always publish the new tick, even for a completely stationary slide.
    if !area(346, 331, 126, 14) {
        return false;
    }
    let mut lo = plot_y(first);
    let mut hi = lo;
    for &sample in &panel.history[..panel.used] {
        let y = plot_y(sample);
        lo = lo.min(y);
        hi = hi.max(y);
    }
    // Both endpoints and every connecting segment fit between these
    // extrema. The square at the newest point spans y-2 through y+3.
    if !area(18, lo - 2, 452, hi - lo + 6) {
        return false;
    }
    let ages = match (old.age_ms != new.age_ms, old.net_age_ms != new.net_age_ms) {
        (false, false) => true,
        (true, false) => area(18, 466, 100, 20),
        (false, true) => area(178, 466, 100, 20),
        (true, true) => area(18, 466, 260, 20),
    };
    if !ages || (old.state() != new.state() && !area(338, 466, 136, 20)) {
        return false;
    }
    old.hold() == new.hold() || area(18, 501, 452, 16)
}

const LINE_H: usize = 18;
const LINE_W: usize = 736;

// The panel already owns the transcript, status and last input row.
// Only borrow spare pixels below them, and leave small windows alone.
pub(super) fn motion_line(
    s: &mut Surface<'_>,
    rows: usize,
    data: Option<Frame>,
) -> Option<super::wm::Rect> {
    let top = rows.checked_mul(21)?.checked_add(12)?;
    let width = s.width();
    if rows < 10 || top.checked_add(LINE_H)? > s.height() || width < LINE_W {
        return None;
    }
    let area = super::wm::Rect::new(
        0,
        i32::try_from(top).ok()?,
        u32::try_from(width).ok()?,
        LINE_H as u32,
    );
    block(s, 0, top, width, LINE_H, GRID);
    let y = top + 1;
    let (label, ink) = live_state(data);
    value(s, 16, y, label, ink);
    if let Some(v) = data {
        value(
            s,
            208,
            y,
            number(i32::from(v.position), " mm").as_str(),
            TEXT,
        );
        value(s, 352, y, number(i32::from(v.speed), " mm/s").as_str(), ink);
        let mut id = TextBuf::<20>::new();
        id.push_str("TICK ");
        id.push_dec(v.tick as u64);
        value(s, 544, y, id.as_str(), SOFT);
    }
    Some(area)
}

fn network(status: u8) -> (&'static str, Rgb) {
    match status {
        wire::THINKING => ("Thinking", GOLD),
        wire::ANSWER => ("Replied", MINT),
        wire::CANCELLED => ("Stopped", SOFT),
        wire::STOPPED => ("No reply", GOLD),
        wire::REPORT => ("Readback", MINT),
        wire::EXPIRED => ("Snapshot", BLUE),
        wire::OLD => ("Expired", GOLD),
        _ => ("Idle", TEXT),
    }
}
fn camera_panel(s: &mut Surface<'_>, feed: Option<&super::vision_feed::Feed>, data: Option<Frame>) {
    use super::{vision_policy as policy, vision_wire as v};
    block(s, 18, 324, 452, 1, EDGE);
    label(s, 18, 332, "VIRTUAL CAMERA", BLUE);
    label(s, 230, 332, "ONBOARD VISION", BLUE);
    block(s, 17, 351, 194, 130, EDGE);
    block(s, 18, 352, 192, 128, GRID);
    let view = feed.and_then(|f| f.view()).filter(|_| data.is_some());
    if let Some(v) = view {
        let pred = v.reading.pred;
        let name = match pred.label {
            v::BLIND => "No image",
            v::UNKNOWN => "Unknown",
            k => v::NAMES.get(k as usize).copied().unwrap_or("Unknown"),
        };
        let ink = match v.cap {
            0 => Rgb::rgb(255, 153, 132),
            policy::CRAWL => GOLD,
            _ => MINT,
        };
        for (y, row) in v.pixels.chunks_exact(v::W).enumerate() {
            for (x, &px) in row.iter().enumerate() {
                let c = Rgb::rgb(
                    ((px >> 11) * 255 / 31) as u8,
                    ((px >> 5 & 63) * 255 / 63) as u8,
                    ((px & 31) * 255 / 31) as u8,
                );
                block(s, 18 + 2 * x, 352 + 2 * y, 2, 2, c)
            }
        }
        if pred.rect.valid() {
            let r = pred.rect;
            let x = 18 + 2 * r.x as usize - 2;
            let y = 352 + 2 * r.y as usize - 2;
            let w = 2 * r.w as usize + 4;
            let h = 2 * r.h as usize + 4;
            for a in [x, x + w - 9] {
                for b in [y, y + h - 2] {
                    block(s, a, b, 9, 2, ink)
                }
            }
            for a in [x, x + w - 2] {
                for b in [y, y + h - 9] {
                    block(s, a, b, 2, 9, ink)
                }
            }
        }
        let mut stamp = TextBuf::<18>::new();
        stamp.push_str("F ");
        stamp.push_dec(v.reading.id.seq);
        label(s, 470 - 8 * stamp.as_str().len(), 332, stamp.as_str(), SOFT);
        value(s, 230, 354, name, TEXT);
        let mut cap = TextBuf::<31>::new();
        cap.push_str(match v.cap {
            0 => "HOLD",
            policy::CRAWL => "SLOW",
            _ => "OPEN",
        });
        cap.push_str("  /  ");
        if v.cap == 0 {
            cap.push_str(policy::action(v.why))
        } else {
            cap.push_dec(v.cap);
            cap.push_str(" mm/s max")
        }
        block(s, 230, 383, 238, 24, GRID);
        block(s, 230, 383, 3, 24, ink);
        label(s, 241, 389, cap.as_str(), ink);
        age_line(s, &v);
        let mut decision = TextBuf::<29>::new();
        decision.push_str("Decision tick  ");
        decision.push_dec(v.tick);
        label(s, 230, 443, decision.as_str(), SOFT);
        let mut strength = TextBuf::<29>::new();
        if (1..=12).contains(&pred.label) {
            strength.push_str("Match margin   ");
            strength.push_dec(pred.score);
            strength.push_byte(b'%')
        } else if pred.label == 0 {
            strength.push_str("No object in view")
        } else {
            strength.push_str("No trusted match")
        }
        label(s, 230, 466, strength.as_str(), SOFT);
    } else {
        label(s, 58, 408, "NO LIVE IMAGE", GOLD);
        let note = if data.is_some() {
            feed.map_or("Starting", |f| f.status())
        } else {
            "No telemetry"
        };
        value(s, 230, 365, note, GOLD);
        label(s, 230, 404, "Waiting for fresh data", SOFT);
        if data.is_some_and(|f| f.hold()) {
            label(s, 230, 436, "Controller on hold", GOLD)
        }
    }
    camera_footer(s, data);
}

fn age_line(s: &mut Surface<'_>, v: &super::vision_feed::Display<'_>) {
    let mut latency = TextBuf::<29>::new();
    latency.push_str("AI  ");
    let micro = (v.reading.end - v.reading.start) / 1000;
    latency.push_dec(micro / 1000);
    latency.push_byte(b'.');
    latency.push_dec(micro / 100 % 10);
    latency.push_str(" ms   Age ");
    latency.push_dec(v.age / 1_000_000);
    latency.push_str(" ms");
    label(s, 230, 420, latency.as_str(), TEXT);
}

fn camera_footer(s: &mut Surface<'_>, data: Option<Frame>) {
    let mut line = TextBuf::<56>::new();
    if let Some(f) = data {
        line.push_str("ROS 2  ");
        line.push_dec(f.age_ms as u64);
        line.push_str(" ms   /   M1  ");
        line.push_dec(f.net_age_ms as u64);
        line.push_str(" ms   /   Chat  ");
        line.push_str(network(f.state()).0)
    } else {
        line.push_str("Waiting for the simulated control loop")
    }
    block(s, 18, 491, 452, 1, EDGE);
    label(s, 18, 501, line.as_str(), SOFT);
}

pub(super) fn draw(p: &Panel, s: &mut Surface<'_>) -> bool {
    draw_for(p, s, content(p))
}
#[cfg(target_os = "uefi")]
pub(super) fn refresh(p: &Panel, s: &mut Surface<'_>, prior: Option<(Frame, u16)>) -> bool {
    if super::robot_port::servo() {
        return servo_draw_for(p, s, content(p), prior);
    }
    draw(p, s)
}

// Only the same accepted picture on top of a clean acknowledged window
// can be kept. An earlier failed display invalidates the caller's prior.
pub(super) fn servo_draw_for(
    p: &Panel, s: &mut Surface<'_>, mode: Content<'_>, prior: Option<(Frame, u16)>,
) -> bool {
    let repeat = matches!((prior, p.current, mode),
        (Some((old, _)), Some(new), Content::Camera(Some(f)))
            if p.native && !p.gap && p.used != 0 && new.tick > old.tick && f.repeats_picture());
    render(p, s, mode, repeat)
}

pub(super) fn draw_for(p: &Panel, s: &mut Surface<'_>, mode: Content<'_>) -> bool {
    servo_draw_for(p, s, mode, None)
}

fn render(p: &Panel, s: &mut Surface<'_>, mode: Content<'_>, repeat: bool) -> bool {
    if s.width() < WIDTH || s.height() < HEIGHT {
        return false;
    }
    let camera = matches!(mode, Content::Camera(_));
    let clear_end = if repeat { 324 } else { HEIGHT };
    block(s, 0, BASE, WIDTH, clear_end - BASE, BG);
    block(s, 0, BASE, WIDTH, 1, EDGE);
    value(
        s,
        18,
        144,
        if camera {
            "AIOS robotics"
        } else if p.native {
            "AIOS motion"
        } else {
            "Motion lab"
        },
        TEXT,
    );
    label(
        s,
        18,
        168,
        if camera {
            "SIMULATION    CPU 1  MOTION    2  M1    3  VISION"
        } else if p.native {
            "SIMULATION   /   CPU 1  MOTION    CPU 2  M1 INFERENCE"
        } else {
            "SIMULATION   /   SINGLE AXIS"
        },
        SOFT,
    );
    let data = p.current.filter(|_| !p.gap);
    let (state, color) = match data {
        None if p.gap => ("NO FEED", GOLD),
        None => ("WAITING", SOFT),
        Some(f) if p.native => live_state(Some(f)),
        Some(f) if f.hold() => ("HOLD", GOLD),
        Some(f) if f.flags & wire::VETO != 0 => ("LIMIT", GOLD),
        Some(f) if f.speed == 0 => ("REST", MINT),
        Some(_) => ("MOVING", MINT),
    };
    let x = 470 - state.len() * 16;
    dot(s, x - 14, 153, color);
    value(s, x, 145, state, color);
    block(s, 18, 185, 452, 81, GRID);
    block(s, 34, 235, 421, 3, QUIET);
    for i in 0..=20 {
        let large = i % 5 == 0;
        block(
            s,
            34 + i * 21,
            238,
            1,
            if large { 7 } else { 4 },
            if large { SOFT } else { QUIET },
        );
    }
    label(s, 31, 250, "0", SOFT);
    label(s, 232, 250, "250", SOFT);
    label(s, 422, 250, "500 mm", SOFT);
    if let Some(f) = data {
        carriage(s, f, color)
    }
    label(s, 18, 280, "POSITION / MM", SOFT);
    label(s, 178, 280, "SPEED / MM/S", SOFT);
    label(s, 338, 280, "GOAL / MM", GOLD);
    for (x, n, c) in [
        (18, data.map(|f| i32::from(f.position)), TEXT),
        (178, data.map(|f| i32::from(f.speed)), color),
        (
            338,
            data.filter(|f| f.goal != 0).map(|f| i32::from(f.goal)),
            GOLD,
        ),
    ] {
        if let Some(v) = n {
            value(s, x, 296, number(v, "").as_str(), c)
        } else {
            value(s, x, 296, "--", QUIET)
        }
    }
    if let Content::Camera(feed) = mode {
        if repeat {
            if let Some(v) = feed.and_then(|f| f.view()) {
                block(s, 228, 418, WIDTH - 228, 14, BG);
                age_line(s, &v);
                block(s, 16, 499, WIDTH - 16, 14, BG);
                camera_footer(s, data);
                return true;
            }
        }
        camera_panel(s, feed, data);
        return true;
    }
    label(s, 18, 331, "POSITION HISTORY", BLUE);
    if let Some(f) = data {
        let mut id = TextBuf::<20>::new();
        id.push_str("TICK ");
        id.push_dec(f.tick as u64);
        label(s, 470 - 8 * id.as_str().len(), 331, id.as_str(), SOFT)
    }
    graph(s, p);
    block(s, 18, 431, 452, 1, EDGE);
    label(s, 18, 447, "ROS 2 SAMPLE AGE", SOFT);
    label(s, 178, 447, "M1 INPUT AGE", SOFT);
    label(s, 338, 447, "CHAT", SOFT);
    for (x, n) in [
        (18, data.map(|f| f.age_ms)),
        (178, data.map(|f| f.net_age_ms)),
    ] {
        match n {
            None => value(s, x, 466, "--", QUIET),
            Some(255) => value(s, x, 466, "Stale", GOLD),
            Some(a) => value(
                s,
                x,
                466,
                number(i32::from(a), " ms").as_str(),
                if x == 18 && a > 40 || a > 100 {
                    GOLD
                } else {
                    TEXT
                },
            ),
        }
    }
    let (t, c) = data.map(|f| network(f.state())).unwrap_or(("--", QUIET));
    value(s, 338, 466, t, c);
    label(
        s,
        18,
        501,
        if p.gap {
            "Display paused. Waiting for fresh telemetry."
        } else if data.is_some_and(|v| v.hold()) {
            "Motion paused. Waiting for fresh control data."
        } else if p.native {
            "ROS 2 CDR   /   Screen on CPU 0   /   Chat read-only"
        } else {
            "Ages at send   /   Chat is read-only"
        },
        SOFT,
    );
    true
}

#[cfg(test)]
mod live_line_tests {
    use super::*;
    use aios_text_render::PixelFormat;

    #[test]
    fn sign_comes_from_velocity_and_stops_take_precedence() {
        assert_eq!(live_state(None).0, "NO FEED");
        for goal in [20, 250, 480] {
            for v in -160..=160 {
                let mut f = Frame {
                    tick: 42,
                    position: 250,
                    speed: v,
                    goal,
                    ..Frame::default()
                };
                for lamp in 0..=wire::OLD {
                    f.flags = lamp << 2;
                    let expected = if v > 0 {
                        "LIVE RIGHT"
                    } else if v < 0 {
                        "LIVE LEFT"
                    } else {
                        "AT REST"
                    };
                    assert_eq!(live_state(Some(f)).0, expected);
                    f.flags |= wire::VETO;
                    assert_eq!(live_state(Some(f)).0, "LIMIT");
                    if v == 0 {
                        f.flags |= wire::HOLD;
                        assert_eq!(live_state(Some(f)).0, "HOLD");
                    }
                }
            }
        }
    }

    #[test]
    fn footer_obeys_grid_tail_and_stride_and_erases_expired_samples() {
        for fmt in [
            PixelFormat::GOP_BGR,
            PixelFormat::GOP_RGB,
            PixelFormat::Bgra8888,
        ] {
            for (w, h, rows, ok) in [
                (752, 724, 33, true),
                (736, 723, 33, true),
                (736, 722, 33, false),
                (735, 750, 33, false),
                (752, 724, 9, false),
                (752, 724, usize::MAX, false),
            ] {
                let stride = w + 9;
                let outside = 0xdea0beef;
                let mut raw = vec![outside; stride * h + 17];
                let frame = Frame {
                    tick: wire::TICK_MASK,
                    position: 480,
                    speed: -160,
                    goal: 448,
                    flags: wire::THINKING << 2,
                    ..Frame::default()
                };
                let draw = |buf: &mut [u32], data| {
                    motion_line(
                        &mut Surface::new(buf, w, h, stride, fmt).unwrap(),
                        rows,
                        data,
                    )
                };
                let area = draw(&mut raw, Some(frame));
                assert_eq!(area.is_some(), ok);
                if !ok {
                    assert!(raw.iter().all(|v| *v == outside));
                    continue;
                }
                assert_eq!(
                    area.unwrap(),
                    super::super::wm::Rect::new(0, 705, w as u32, 18)
                );
                for (i, v) in raw.iter().enumerate() {
                    assert_eq!(
                        *v != outside,
                        (705..723).contains(&(i / stride)) && i % stride < w
                    );
                }
                let mut expected = vec![outside; stride * h + 17];
                {
                    let mut s = Surface::new(&mut expected, w, h, stride, fmt).unwrap();
                    block(&mut s, 0, 705, w, 18, GRID);
                    for (x, txt, c) in [
                        (16, "LIVE LEFT", MINT),
                        (208, "480 mm", TEXT),
                        (352, "-160 mm/s", MINT),
                        (544, "TICK 2097151", SOFT),
                    ] {
                        value(&mut s, x, 706, txt, c);
                    }
                }
                assert!(raw == expected);
                assert!(draw(&mut raw, None).is_some());
                let mut clean = vec![outside; stride * h + 17];
                assert!(draw(&mut clean, None).is_some());
                assert!(clean == raw && clean != expected);
                assert!(
                    (705..723).all(|y| (208..w).all(|x| raw[stride * y + x] == GRID.to_pixel(fmt)))
                );
            }
        }
    }
}
