//! Framebuffer console the shell can see.
//!
//! Workbuddy's [`TextTerminal`] is rendered into an offscreen DRAM buffer in the
//! device's GOP format, then handed to Antigravity's bounded dirty-region blit under
//! `with_surface`. No logging and no allocation inside that lock (rules G1 and G2).
//! The buffer is allocated once on the shell thread before the lock is taken.
//!
//! Architecture ownership:
//! - Antigravity owns backend geometry, viewport layout/scaling, margins, framing accent lines,
//!   and hardware MMIO blit transfers.
//! - Grok owns input semantics, line editing marks ([`LineEdit`]), wrapped erasure across rows,
//!   buffer capacity limits, and output draining ([`mirror`]).
//! - Workbuddy owns terminal cell state and raster rendering ([`draw_cell`], [`TextTerminal`]).
//!
//! The first paint draws the whole grid, so the offscreen buffer is fully initialised.
//! After that, a keystroke redraws only the cells [`Damage`] names and blits only those rows.
//! A scroll still redraws the grid. A newline that does not scroll does not blit.
//!
//! Two independent timing surfaces exist. Grok's [`super::telemetry`] records edit and
//! present stamps for the `kbdtime` command, and only fires when the `kbd-telemetry`
//! feature is built in. [`PresentationTimings`] here is Antigravity's opt-in per-stage
//! record, armed by [`enable_timing`]; it measures rasterization, lock wait and the MMIO
//! copy separately. Neither allocates or logs, and both stamp outside `with_surface`.

use core::cell::UnsafeCell;
use crate::{graphics as console_graphics, desktop::session as console_session};
use super::fallback_notice::Notice;

use aios_ps2kbd::{Damage, LineEdit};
use aios_text_render::{draw_cell, PixelFormat as CrateFormat, Surface, TextTerminal};

use super::mirror;
use crate::graphics::viewport::{GridMargins, PresentationStats, Viewport};

const COLS: usize = 80;
const ROWS: usize = 24;

/// Preallocated record of a single presentation pass's stage timestamps (in TSC cycles).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PresentationTimings {
    /// Entry of `present()`
    pub tsc_start: u64,
    /// Completion of offscreen rasterization / cell rendering
    pub tsc_rasterized: u64,
    /// Acquisition of hardware device lock inside `with_surface`
    pub tsc_locked: u64,
    /// Completion of volatile MMIO blit transfer
    pub tsc_copied: u64,
    /// Release of lock and completion of presentation
    pub tsc_done: u64,
    /// Number of pixels transferred in this pass
    pub pixels: usize,
    /// True if full frame redraw, false if sub-rectangle damage blit
    pub is_full: bool,
}

impl PresentationTimings {
    /// Duration of offscreen rasterization in TSC cycles.
    #[inline]
    pub fn rasterize_cycles(&self) -> u64 {
        self.tsc_rasterized.saturating_sub(self.tsc_start)
    }

    /// Duration of lock acquisition wait in TSC cycles.
    #[inline]
    pub fn lock_wait_cycles(&self) -> u64 {
        self.tsc_locked.saturating_sub(self.tsc_rasterized)
    }

    /// Duration of volatile MMIO transfer in TSC cycles.
    #[inline]
    pub fn copy_cycles(&self) -> u64 {
        self.tsc_copied.saturating_sub(self.tsc_locked)
    }

    /// Total presentation duration from entry to completion in TSC cycles.
    #[inline]
    pub fn total_cycles(&self) -> u64 {
        self.tsc_done.saturating_sub(self.tsc_start)
    }
}

#[inline(always)]
fn now_tsc() -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        crate::arch::x86_64::apic::rdtsc()
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        0
    }
}

struct Cons {
    term: TextTerminal<COLS, ROWS>,
    edit: LineEdit<COLS, ROWS>,
    off: Option<alloc::vec::Vec<u32>>,
    vp: Option<Viewport>,
    stats: PresentationStats,
    timing_enabled: bool,
    latest_timing: PresentationTimings,
    on: bool,
    bordered: bool,
}

struct ConsCell(UnsafeCell<Cons>);

// Shell thread only. The mirror it drains is synchronized separately.
unsafe impl Sync for ConsCell {}

static CONS: ConsCell = ConsCell(UnsafeCell::new(Cons {
    term: TextTerminal::new(),
    edit: LineEdit::new(),
    off: None,
    vp: None,
    stats: PresentationStats {
        full_redraws: 0,
        partial_blits: 0,
        pixels_transferred: 0,
        bytes_transferred: 0,
    },
    timing_enabled: false,
    latest_timing: PresentationTimings {
        tsc_start: 0,
        tsc_rasterized: 0,
        tsc_locked: 0,
        tsc_copied: 0,
        tsc_done: 0,
        pixels: 0,
        is_full: false,
    },
    on: false,
    bordered: false,
}));

fn cons() -> &'static mut Cons {
    unsafe { &mut *CONS.0.get() }
}

/// Enable or disable opt-in presentation stage timestamp recording.
pub fn enable_timing(enable: bool) {
    cons().timing_enabled = enable;
}

/// Query whether presentation stage timestamp recording is currently enabled.
pub fn is_timing_enabled() -> bool {
    cons().timing_enabled
}

/// Retrieve the latest presentation timing record if enabled.
pub fn latest_timing() -> Option<PresentationTimings> {
    let c = cons();
    if c.on && c.timing_enabled {
        Some(c.latest_timing)
    } else {
        None
    }
}

/// Retrieve cumulative presentation statistics.
pub fn presentation_stats() -> Option<PresentationStats> {
    let c = cons();
    if c.on {
        Some(c.stats)
    } else {
        None
    }
}

// Reserve before zeroing so a refused allocation can leave the serial shell usable.
fn offscreen_buffer(words: usize) -> Option<alloc::vec::Vec<u32>> {
    let mut buffer = alloc::vec::Vec::new();
    buffer.try_reserve_exact(words).ok()?;
    buffer.resize(words, 0);
    Some(buffer)
}

pub fn begin() {
    let c = cons();
    let Some(desc) = crate::graphics::descriptor() else {
        c.on = false;
        c.vp = None;
        c.bordered = false;
        return;
    };

    let vp = match Viewport::compute(
        desc.width,
        desc.height,
        desc.stride,
        COLS,
        ROWS,
        GridMargins { x: 0, y: 0 },
        2, // Max scale 2
    ) {
        Ok(vp) => vp,
        Err(e) => {
            crate::kprintln!("[KBD] fb layout refused: {:?}", e);
            c.on = false;
            c.vp = None;
            c.bordered = false;
            return;
        }
    };

    let words = match vp.required_buffer_words() {
        Ok(w) => w,
        Err(_) => {
            c.on = false;
            c.vp = None;
            c.bordered = false;
            return;
        }
    };

    if c.off.as_ref().map_or(true, |buf| buf.len() < words) {
        let Some(buffer) = offscreen_buffer(words) else {
            c.on = false;
            c.vp = None;
            c.bordered = false;
            crate::kprintln!("[KBD] fb buffer allocation refused; serial console only");
            return;
        };
        c.off = Some(buffer);
    }
    c.vp = Some(vp);
    c.term.reset();
    c.edit.clear();
    c.term.set_colors(11, 0);
    c.term.write_str("AIOS kbd console - i8042 set 1 poll\n");
    c.on = true;
    present(c, Damage::full(COLS, ROWS));

    crate::kprintln!(
        "[KBD] fb {}x{} cells fmt={} scale={} at ({},{})",
        COLS,
        ROWS,
        desc.format.name(),
        vp.scale,
        vp.offset_x,
        vp.offset_y
    );
}

/// Stop the framebuffer console: every entry point above no-ops until
/// [`begin`] runs again. For a screen another owner took over — the console
/// must not keep painting over a compositor this boot did not install.
pub fn stop() {
    let c = cons();
    c.on = false;
    c.vp = None;
    c.bordered = false;
}

pub fn prompt() {
    let c = cons();
    if !c.on {
        return;
    }
    c.edit.clear();
    c.term.set_colors(10, 0);
    let mut dmg = Damage::none();
    for byte in b"aios> " {
        dmg = dmg.union(c.edit.write_output(&mut c.term, *byte));
    }
    c.term.set_colors(7, 0);
    present(c, dmg);
}

pub fn insert(byte: u8) {
    let c = cons();
    if !c.on {
        return;
    }
    c.term.set_colors(7, 0);
    let dmg = match byte {
        0x20..=0x7E => c.edit.insert_char(&mut c.term, byte as char),
        b'\t' => c.edit.insert_tab(&mut c.term),
        _ => {
            // Stored by the shell, not drawn. No present, so no present stamp.
            super::telemetry::edit_done(aios_ps2kbd::FLAG_REJECTED);
            return;
        }
    };
    present_edit(c, dmg);
}

pub fn backspace() {
    let c = cons();
    if !c.on {
        return;
    }
    c.term.set_colors(7, 0);
    let dmg = c.edit.backspace(&mut c.term);
    present_edit(c, dmg);
}

pub fn newline() {
    let c = cons();
    if !c.on {
        return;
    }
    let dmg = c.edit.break_line(&mut c.term);
    present_edit(c, dmg);
}

pub fn flush_output() {
    let c = cons();
    if !c.on {
        while mirror::pop().is_some() {}
        let _ = mirror::take_truncated();
        return;
    }
    c.term.set_colors(15, 0);
    let mut dmg = Damage::none();
    while let Some(byte) = mirror::pop() {
        dmg = dmg.union(c.edit.write_output(&mut c.term, byte));
    }
    if mirror::take_truncated() {
        for byte in b"\n[kbd: output truncated]\n" {
            dmg = dmg.union(c.edit.write_output(&mut c.term, *byte));
        }
    }
    present(c, dmg);
}

/// Stamp edit, then present, then stamp present after the blit lock is gone.
///
/// `present` releases `with_surface` before it returns, so the TSC stamps stay
/// outside that lock. Empty damage returns from `present` without a blit; the
/// present stamp records that with `FLAG_EMPTY_DAMAGE`. `prompt` and
/// `flush_output` do not call this, so neither is paired with the keystroke
/// that preceded it.
fn present_edit(c: &mut Cons, dmg: Damage) {
    super::telemetry::edit_done(0);
    let empty = dmg.is_empty();
    present(c, dmg);
    super::telemetry::present_done(if empty {
        aios_ps2kbd::FLAG_EMPTY_DAMAGE
    } else {
        0
    });
}

enum Blit {
    Full,
    SubRect {
        sub_x: usize,
        sub_y: usize,
        sub_w: usize,
        sub_h: usize,
    },
}

struct NoticeCell(UnsafeCell<Notice>);
// The same BSP shell-thread owner as CONS; no IRQ touches this latch.
unsafe impl Sync for NoticeCell {}
static FALLBACK_NOTICE: NoticeCell = NoticeCell(UnsafeCell::new(Notice::new()));

fn present(c: &mut Cons, dmg: Damage) {
    let notice = unsafe { &mut *FALLBACK_NOTICE.0.get() };
    present_with_notice(c, dmg, notice);
}

fn present_with_notice(c: &mut Cons, dmg: Damage, notice: &mut Notice) {
    // Only begin() arms this private console; its sole kernel caller is the
    // post-session shell handoff. Before that, even explicit presents stay inert.
    if !c.on || !console_session::display_available() {
        return;
    }
    if dmg.is_empty() && !notice.pending() {
        return;
    }
    let timing_on = c.timing_enabled;
    let tsc_start = if timing_on { now_tsc() } else { 0 };

    let first = !c.bordered;
    let Some(desc) = console_graphics::descriptor() else {
        return;
    };
    let Some(vp) = c.vp else {
        return;
    };
    let fmt = match desc.format {
        console_graphics::PixelFormat::Bgr => CrateFormat::GOP_BGR,
        console_graphics::PixelFormat::Rgb => CrateFormat::GOP_RGB,
    };
    let Some(off) = c.off.as_mut() else {
        return;
    };

    let Ok(mut surface) = Surface::new(off, vp.pix_w, vp.pix_h, vp.pix_w, fmt) else {
        return;
    };

    // Initialize the backing state once, after the viewport/buffer are usable.
    // Pending retries use that same text and force a complete transfer.
    notice.prepare(&mut c.term, &mut c.edit, console_graphics::fallback_reason());
    let full = dmg.full || first || notice.pending();
    let blit = if full {
        if c.term.render_into(&mut surface).is_err() {
            return;
        }
        Blit::Full
    } else {
        // `pix_w` is `cols * cell_w` and `pix_h` is `rows * cell_h`, and this
        // surface is that size, so the stored cell size is what `cell_size`
        // would return. `COLS` and `ROWS` are the grid `compute` was given.
        let (cell_w, cell_h) = (vp.cell_w, vp.cell_h);
        let Some((sub_x, sub_y, sub_w, sub_h)) = dmg.pixel_rect(COLS, ROWS, cell_w, cell_h) else {
            return;
        };
        let x0 = (dmg.x0 as usize).min(COLS - 1);
        let y0 = (dmg.y0 as usize).min(ROWS - 1);
        let x1 = (dmg.x1 as usize).min(COLS - 1);
        let y1 = (dmg.y1 as usize).min(ROWS - 1);
        if y0 > y1 || x0 > x1 {
            return;
        }
        for y in y0..=y1 {
            for x in x0..=x1 {
                if let Some(cell) = c.term.cell(x, y) {
                    draw_cell(&mut surface, x * cell_w, y * cell_h, cell_w, cell_h, &cell);
                }
            }
        }
        Blit::SubRect {
            sub_x,
            sub_y,
            sub_w,
            sub_h,
        }
    };
    drop(surface);

    let tsc_rasterized = if timing_on { now_tsc() } else { 0 };

    let mut transferred = 0usize;
    let mut tsc_locked = 0u64;
    let mut tsc_copied = 0u64;
    let is_full_frame = matches!(blit, Blit::Full);
    // False only when this pass owed a border and the surface cut it off.
    let mut framed = true;

    // Ownership may have changed since rasterization. Never touch the screen
    // for a compositor, including one installed while its borrow is held.
    if !console_session::display_available() {
        return;
    }
    let painted = console_graphics::with_surface(|hw| {
        if !console_session::display_available() {
            return false;
        }
        if timing_on {
            tsc_locked = now_tsc();
        }
        if first {
            // Bottom-right border pixel, when this layout has a bottom border.
            let mut border_end = None;
            if vp.offset_x >= 4 && vp.offset_y >= 4 {
                hw.fill_rect(
                    vp.offset_x.saturating_sub(4),
                    vp.offset_y.saturating_sub(4),
                    vp.pix_w + 8,
                    vp.pix_h + 8,
                    console_graphics::Color::CYAN,
                );
                border_end = Some((
                    vp.offset_x + vp.pix_w + 3,
                    vp.offset_y + vp.pix_h + 3,
                ));
            } else if vp.offset_y >= 2 {
                // Top and bottom accent lines when console spans screen width
                hw.fill_rect(
                    0,
                    vp.offset_y.saturating_sub(2),
                    vp.screen_w,
                    2,
                    console_graphics::Color::CYAN,
                );
                let bot_y = vp.offset_y + vp.pix_h;
                if bot_y < vp.screen_h {
                    hw.fill_rect(0, bot_y, vp.screen_w, 2, console_graphics::Color::CYAN);
                    border_end = Some((vp.screen_w - 1, (bot_y + 2).min(vp.screen_h) - 1));
                }
            }
            // fill_rect clips silently. Repeat the last border pixel through the
            // counted blit, so a clipped border is seen and stays owed.
            if let Some((x, y)) = border_end {
                let cyan = [console_graphics::Color::CYAN.to_pixel_val(desc.format)];
                framed = hw.blit_subrect(
                    &cyan,
                    1,
                    console_graphics::surface::SubRect::new(0, 0, 1, 1),
                    x,
                    y,
                ) == 1;
            }
        }
        match blit {
            Blit::Full => {
                transferred = hw.blit_subrect(
                    off,
                    vp.pix_w,
                    console_graphics::surface::SubRect::new(0, 0, vp.pix_w, vp.pix_h),
                    vp.offset_x,
                    vp.offset_y,
                );
            }
            Blit::SubRect {
                sub_x,
                sub_y,
                sub_w,
                sub_h,
            } => {
                transferred = hw.blit_subrect(
                    off,
                    vp.pix_w,
                    console_graphics::surface::SubRect::new(sub_x, sub_y, sub_w, sub_h),
                    vp.offset_x + sub_x,
                    vp.offset_y + sub_y,
                );
            }
        }
        if timing_on {
            tsc_copied = now_tsc();
        }
        true
    })
    .unwrap_or(false);

    let tsc_done = if timing_on { now_tsc() } else { 0 };

    if painted {
        // The summary and the first-frame border stay pending together until one
        // full pass lands every text pixel and the whole border.
        let grid = vp.pix_w.checked_mul(vp.pix_h);
        if is_full_frame && framed {
            notice.acknowledge(transferred, grid);
            if grid == Some(transferred) {
                c.bordered = true;
            }
        }
        c.stats.record_transfer(transferred, is_full_frame);
        if timing_on {
            c.latest_timing = PresentationTimings {
                tsc_start,
                tsc_rasterized,
                tsc_locked,
                tsc_copied,
                tsc_done,
                pixels: transferred,
                is_full: is_full_frame,
            };
        }
    }
}
