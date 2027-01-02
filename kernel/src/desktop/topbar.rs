//! DESKTOP-3 — the top bar's content: session name, clock, CPU count, memory.
//!
//! Pure by construction: no device, no `crate::` item, no allocation. The
//! session calls [`paint`] with the window's client surface (the bar is a
//! borderless panel, so its client area is the whole bar) and the numbers the
//! data provider gave it.
//!
//! The numbers arrive as a plain [`BarData`] rather than as the provider's own
//! type, so this module — and its host tests — do not depend on a module that
//! may still be changing. The session maps the provider's snapshot onto
//! [`BarData`] in one place.
//!
//! A field the machine cannot measure is printed as `--`, never as a zero: a
//! zero reads as a measurement, and `MEM 0/0 MiB` would be a claim the kernel
//! never made.

use aios_text_render::Surface;

use super::look::{self, Look, Rgb, TextBuf};

/// The session name shown at the left of the bar.
pub const SESSION_NAME: &str = "MEOW";

/// What the bar prints so the launcher's key is discoverable. Dropped rather
/// than drawn over the clock on a narrow bar.
pub const HINT: &str = "Tab: menu";

/// Padding at the left and right ends of the bar, in pixels.
pub const PAD_X: usize = 12;

/// Gap between two items on the bar, in pixels.
pub const ITEM_GAP: usize = 18;

/// Side of the bitmap cat emblem that marks the session name, in pixels.
pub const MARK: usize = 8;

/// Gap between the accent square and the session name, in pixels.
pub const MARK_GAP: usize = 6;

/// The numbers the bar and the system-info window show.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BarData {
    /// Wall-clock time of day as `(hour, minute, second)`, or `None` when the
    /// machine has no clock source.
    pub clock: Option<(u8, u8, u8)>,
    /// Seconds since boot.
    pub uptime_secs: u64,
    /// CPUs currently online.
    pub cpu_online: u32,
    /// CPUs the kernel knows about.
    pub cpu_total: u32,
    /// Physical memory in use, in KiB.
    pub mem_used_kb: u64,
    /// Physical memory the kernel manages, in KiB.
    pub mem_total_kb: u64,
}

impl BarData {
    /// What a provider reports when it can measure nothing.
    pub const UNAVAILABLE: BarData = BarData {
        clock: None,
        uptime_secs: 0,
        cpu_online: 0,
        cpu_total: 0,
        mem_used_kb: 0,
        mem_total_kb: 0,
    };

    /// Whether any field carries a real measurement.
    pub const fn is_available(&self) -> bool {
        self.cpu_total != 0 || self.mem_total_kb != 0 || self.uptime_secs != 0
    }

    /// Memory in use as a percentage of total, `0..=100`, or `None` when the
    /// total is unknown or zero. A used count above the total clamps to 100
    /// rather than reading as more than everything.
    pub const fn mem_used_percent(&self) -> Option<u8> {
        if self.mem_total_kb == 0 {
            return None;
        }
        let pct = (self.mem_used_kb as u128 * 100) / (self.mem_total_kb as u128);
        Some(if pct > 100 { 100 } else { pct as u8 })
    }

    /// Uptime as `(hours, minutes, seconds)`.
    pub const fn uptime_hms(&self) -> (u64, u64, u64) {
        (
            self.uptime_secs / 3600,
            (self.uptime_secs / 60) % 60,
            self.uptime_secs % 60,
        )
    }
}

/// The clock as `HH:MM:SS`, or `--:--:--` when there is no clock source.
pub fn clock_text(data: &BarData) -> TextBuf<8> {
    let mut t = TextBuf::<8>::new();
    match data.clock {
        Some((h, m, s)) => t.push_hms(h as u64, m, s),
        None => t.push_str("--:--:--"),
    }
    t
}

/// The CPU count as `CPU <online>/<total>`, or `CPU --` when unknown.
pub fn cpu_text(data: &BarData) -> TextBuf<24> {
    let mut t = TextBuf::<24>::new();
    t.push_str("CPU ");
    if data.cpu_total == 0 {
        t.push_str("--");
    } else {
        t.push_dec(data.cpu_online as u64);
        t.push_byte(b'/');
        t.push_dec(data.cpu_total as u64);
    }
    t
}

/// Memory as `MEM <used>/<total> MiB`, or `MEM --` when unknown. Whole MiB:
/// the bar has room for a number, not for a KiB count.
pub fn mem_text(data: &BarData) -> TextBuf<32> {
    let mut t = TextBuf::<32>::new();
    t.push_str("MEM ");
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

/// The text scale a `w x h` bar gets: 2 when a 16-pixel line fits the bar's
/// height and the typical readings fit its width, else 1.
///
/// The 8-pixel font is legible but small on a 1024-wide screen, and the bar is
/// the one place where a number has to be read at a glance; doubling it there
/// costs nothing because the bar has the height for it.
pub const fn scale_for(w: usize, h: usize) -> usize {
    if h >= 2 * look::GLYPH_PX + 8 && w >= WIDE_W {
        2
    } else {
        1
    }
}

/// Typical character budgets for the right-hand readouts at scale 2:
/// `MEM 1024/16384 MiB` (18), `CPU 16/16` (9), `HH:MM:SS` (8).
const WIDE_MEM_CHARS: usize = 18;
const WIDE_CPU_CHARS: usize = 9;
const WIDE_CLOCK_CHARS: usize = 8;

/// The narrowest bar that still takes every item at scale 2: the session name
/// with its marker, the launcher hint, the memory readout, the CPU count, the
/// clock, and the four gaps between them.
pub const WIDE_W: usize = 2 * PAD_X
    + (MARK
        + MARK_GAP
        + (SESSION_NAME.len()
            + HINT.len()
            + WIDE_MEM_CHARS
            + WIDE_CPU_CHARS
            + WIDE_CLOCK_CHARS)
            * look::GLYPH_PX
        + 4 * ITEM_GAP)
        * 2;

/// Paint the bar into `surface`.
///
/// Items are laid out from the right edge inwards — clock, then CPU count,
/// then memory — and an item that would run into the session name is dropped
/// rather than drawn over it, so a narrow screen loses the memory readout
/// before it loses the clock.
pub fn paint(surface: &mut Surface<'_>, data: &BarData, look: &Look) {
    let (w, h) = (surface.width(), surface.height());
    let format = surface.format();
    surface.fill_rect(0, 0, w, h, look.bar_bg.to_pixel(format));

    let scale = scale_for(w, h);
    let text_h = look::GLYPH_PX * scale;
    let mark = MARK * scale;
    let text_y = h.saturating_sub(text_h) / 2;
    let mark_y = h.saturating_sub(mark) / 2;
    look::art::draw_cat_mark(surface, PAD_X, mark_y, look.bar_accent, scale);
    let name_x = PAD_X + mark + MARK_GAP * scale;
    look::draw_text(surface, name_x, text_y, SESSION_NAME, look.bar_fg, scale);
    let name_end = name_x + look::text_width(SESSION_NAME, scale);

    let clock = clock_text(data);
    let cpu = cpu_text(data);
    let mem = mem_text(data);
    let hint_w = look::text_width(HINT, scale);
    let clock_w = look::text_width(clock.as_str(), scale);
    let cpu_w = look::text_width(cpu.as_str(), scale);
    let mem_w = look::text_width(mem.as_str(), scale);

    // WIDE_W budgets typical readings. A value gaining a digit should not
    // hide the entire field if the four gaps can absorb the extra width.
    // Keep at least one glyph between items. If even that cannot fit, use
    // normal spacing and let the priority rules below drop whole fields.
    let content = name_end + hint_w + clock_w + cpu_w + mem_w + PAD_X;
    let room = w.saturating_sub(content) / 4;
    let normal = ITEM_GAP * scale;
    let gap = if room >= text_h { normal.min(room) } else { normal };

    // The launcher's key, next to the session name — but never at the cost of
    // the clock, which is the one item a narrow bar has to keep. A bar that
    // cannot hold the hint and the clock together drops the hint.
    let hint_x = name_end + gap;
    let left_end = if hint_x + hint_w + gap + clock_w <= w.saturating_sub(PAD_X) {
        look::draw_text(surface, hint_x, text_y, HINT, look.bar_dim, scale);
        hint_x + hint_w
    } else {
        name_end
    };
    let items: [(&str, Rgb, usize); 3] = [
        (clock.as_str(), look.bar_fg, clock_w),
        (cpu.as_str(), look.bar_dim, cpu_w),
        (mem.as_str(), look.bar_dim, mem_w),
    ];
    let mut right = w.saturating_sub(PAD_X);
    for (index, (text, color, tw)) in items.into_iter().enumerate() {
        if tw == 0 || right < tw {
            break;
        }
        let x = right - tw;
        // Once the hint is gone the clock may use the last few pixels of
        // spare space. Leave half a glyph clear of the name. Lower-priority
        // items still need the full inter-item gap.
        let clearance = if index == 0 && left_end == name_end {
            text_h / 2
        } else {
            gap
        };
        if x < left_end + clearance {
            break;
        }
        look::draw_text(surface, x, text_y, text, color, scale);
        right = x.saturating_sub(gap);
    }
}
