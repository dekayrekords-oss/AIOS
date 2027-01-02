//! DESKTOP-3 — the system-info window's content: uptime, CPUs, memory and a
//! memory gauge.
//!
//! Pure by construction: no device, no `crate::` item, no allocation. The
//! session calls [`paint`] with the window's client surface and the same
//! [`BarData`] the top bar uses, so the two can never disagree about a number.
//!
//! An unmeasurable field prints `--`. The gauge is drawn only when the total
//! is known, because an empty gauge next to a `--` would read as "memory is
//! fine".

use aios_text_render::Surface;

use super::look::{self, Look, TextBuf};
use super::topbar::BarData;

/// Padding between the client edge and the text, in pixels.
pub const PAD: usize = 10;

/// Height of the memory gauge, in pixels.
pub const GAUGE_H: usize = 10;

/// Width of the label column, in characters.
const LABEL_CHARS: usize = 7;

/// The narrowest client that takes every row at scale 2: padding, a
/// seven-character label column, the longest value the window prints
/// (`512/2048 MiB`), and the padding again.
pub const WIDE_W: usize = 326;

/// The shortest client that takes the heading, the three rows and the gauge at
/// scale 2.
pub const WIDE_H: usize = 128;

/// The window's heading.
pub const HEADING: &str = "System";

/// The text scale a `w x h` client gets: 2 when every row and the gauge fit,
/// else 1.
pub const fn scale_for(w: usize, h: usize) -> usize {
    if w >= WIDE_W && h >= WIDE_H {
        2
    } else {
        1
    }
}

/// Distance between two text rows at `scale`.
pub const fn line_h(scale: usize) -> usize {
    look::GLYPH_PX * scale + 6
}

/// The y coordinate the memory gauge starts at, for a client drawn at `scale`.
pub const fn gauge_y(scale: usize) -> usize {
    PAD + (line_h(scale) + 2) + 3 * line_h(scale)
}

/// Uptime as `HH:MM:SS`, or `--:--:--`.
pub fn uptime_text(data: &BarData) -> TextBuf<16> {
    let mut t = TextBuf::<16>::new();
    if data.is_available() {
        let (h, m, s) = data.uptime_hms();
        t.push_hms(h, m as u8, s as u8);
    } else {
        t.push_str("--:--:--");
    }
    t
}

/// The CPU count as `<online>/<total> online`, or `--`.
pub fn cpus_text(data: &BarData) -> TextBuf<32> {
    let mut t = TextBuf::<32>::new();
    if data.cpu_total == 0 {
        t.push_str("--");
    } else {
        t.push_dec(data.cpu_online as u64);
        t.push_byte(b'/');
        t.push_dec(data.cpu_total as u64);
        t.push_str(" online");
    }
    t
}

/// Memory as `<used>/<total> MiB`, or `--`.
pub fn memory_text(data: &BarData) -> TextBuf<32> {
    let mut t = TextBuf::<32>::new();
    if data.mem_total_kb == 0 {
        t.push_str("--");
    } else {
        t.push_dec(data.mem_used_kb / 1024);
        t.push_byte(b'/');
        t.push_dec(data.mem_total_kb / 1024);
        t.push_str(" MiB");
    }
    t
}

/// Paint the system-info content into `surface`, which is the window's client
/// area.
///
/// Rows that would fall below the client area are not drawn; the gauge is
/// drawn only when the memory total is known and there is room for it.
pub fn paint(surface: &mut Surface<'_>, data: &BarData, look: &Look) {
    let (w, h) = (surface.width(), surface.height());
    let format = surface.format();
    surface.fill_rect(0, 0, w, h, look.client_bg.to_pixel(format));

    let scale = scale_for(w, h);
    let text_h = look::GLYPH_PX * scale;
    let value_x = PAD + LABEL_CHARS * text_h;
    let mut y = PAD;
    if y + text_h > h {
        return;
    }
    look::draw_text(surface, PAD, y, HEADING, look.bar_accent, scale);
    let rule_y = y + text_h + 3;
    let rule_w = w.saturating_sub(2 * PAD);
    if rule_w > 0 && rule_y < h {
        surface.fill_rect(PAD, rule_y, rule_w, 1, look::art::DOCK_DIVIDER.to_pixel(format));
        let accent_w = look::text_width(HEADING, scale).min(rule_w);
        surface.fill_rect(PAD, rule_y, accent_w, 1, look.bar_accent.to_pixel(format));
    }
    y += line_h(scale) + 2;

    let uptime = uptime_text(data);
    let cpus = cpus_text(data);
    let memory = memory_text(data);
    let rows: [(&str, &str); 3] = [
        ("Uptime", uptime.as_str()),
        ("CPUs", cpus.as_str()),
        ("Memory", memory.as_str()),
    ];
    for (label, value) in rows {
        if y + text_h > h {
            return;
        }
        look::draw_text(surface, PAD, y, label, look.text_dim, scale);
        look::draw_text(surface, value_x, y, value, look.text_fg, scale);
        y += line_h(scale);
    }

    let gauge_w = w.saturating_sub(2 * PAD);
    if gauge_w == 0 || y + GAUGE_H > h {
        return;
    }
    let frame_px = look::art::KEYCAP_BORDER.to_pixel(format);
    if y > 0 {
        surface.fill_rect(PAD, y - 1, gauge_w, 1, frame_px);
    }
    surface.fill_rect(PAD, y, gauge_w, GAUGE_H, look.gauge_bg.to_pixel(format));
    if let Some(pct) = data.mem_used_percent() {
        let fill = gauge_w * pct as usize / 100;
        surface.fill_rect(PAD, y, fill, GAUGE_H, look.gauge_fg.to_pixel(format));
    }
    if y + GAUGE_H < h {
        surface.fill_rect(PAD, y + GAUGE_H, gauge_w, 1, frame_px);
    }
}
