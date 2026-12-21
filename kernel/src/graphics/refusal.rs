//! Allocation-free fatal boot-refusal display for post-ExitBootServices `K` halts.
//!
//! Draws bounded diagnostic text directly onto an already identity-mapped GOP
//! framebuffer only while the kernel PML4 is active on the bootstrap processor
//! and before any test battery, compositor, or fallback console acquires the
//! screen. Never allocates, spins on a contended lock, calls firmware services,
//! or touches mutable desktop session state.

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};

use aios_text_render::{draw_cell, Cell, PixelFormat as TextFormat, Surface, GLYPH_H, GLYPH_W};

use super::framebuffer::{FramebufferDescriptor, PixelFormat};
use super::surface::{Color, FramebufferSurface};

/// Maximum raw diagnostic bytes retained or scanned for a fatal refusal screen.
pub const MAX_MESSAGE_BYTES: usize = 512;
/// Maximum character columns rendered per line.
pub const MAX_COLS: usize = 76;
/// Maximum wrapped diagnostic body rows rendered below the header.
pub const MAX_BODY_ROWS: usize = 12;

/// Sentinel byte produced by [`layout_message`] for non-ASCII or control input,
/// rendered via `aios_text_render::FALLBACK_GLYPH`.
pub const FALLBACK_BYTE: u8 = 0x7F;

/// Opaque background matching `aios_text_render` palette index 4 (`0x00, 0x00, 0xAA`).
pub const BG_COLOR: Color = Color::rgb(0x00, 0x00, 0xAA);
const BG_INDEX: u8 = 4;
/// Bright yellow header matching palette index 11 (`0xFF, 0xFF, 0x55`).
const HEADER_FG_INDEX: u8 = 11;
/// Bright white diagnostic text matching palette index 15 (`0xFF, 0xFF, 0xFF`).
const BODY_FG_INDEX: u8 = 15;
const HEADER_BYTES: &[u8] = b"AIOS BOOT REFUSAL";
const MAX_CELL_SIDE: usize = 16;

const PHASE_UNARMED: u8 = 0;
const PHASE_ARMING: u8 = 1;
const PHASE_ARMED: u8 = 2;
const PHASE_REVOKED: u8 = 3;

const CR3_ADDR_MASK: u64 = 0x000f_ffff_ffff_f000;

/// Atomic phase, page-table, BSP, and one-shot latch gate for `K`-phase drawing.
pub struct RefusalAdmission {
    phase: AtomicU8,
    expected_pml4: AtomicU64,
    aps_started: AtomicBool,
    bsp_apic_id: AtomicU32,
    claimed: AtomicBool,
}

impl RefusalAdmission {
    pub const fn new() -> Self {
        Self {
            phase: AtomicU8::new(PHASE_UNARMED),
            expected_pml4: AtomicU64::new(0),
            aps_started: AtomicBool::new(false),
            bsp_apic_id: AtomicU32::new(0),
            claimed: AtomicBool::new(false),
        }
    }

    /// Arm fatal refusal display once after the kernel PML4 is active in `CR3`.
    pub fn arm(&self, active_pml4: u64, has_descriptor: bool) -> bool {
        let pml4 = active_pml4 & CR3_ADDR_MASK;
        if !has_descriptor || pml4 == 0 {
            return false;
        }
        if self
            .phase
            .compare_exchange(
                PHASE_UNARMED,
                PHASE_ARMING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return false;
        }
        self.expected_pml4.store(pml4, Ordering::Release);
        self.phase
            .compare_exchange(
                PHASE_ARMING,
                PHASE_ARMED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// Require exact BSP hardware identity before the first AP leaves reset.
    pub fn note_ap_startup(&self, bsp_apic_id: u32) {
        self.bsp_apic_id.store(bsp_apic_id, Ordering::Release);
        self.aps_started.store(true, Ordering::Release);
    }

    /// Permanently revoke direct fatal drawing before battery, compositor, or fallback takeover.
    pub fn revoke(&self) {
        self.phase.store(PHASE_REVOKED, Ordering::Release);
    }

    fn caller_is_admitted_bsp(&self, caller_apic_id: impl FnOnce() -> u32) -> bool {
        if !self.aps_started.load(Ordering::Acquire) {
            return true;
        }
        caller_apic_id() == self.bsp_apic_id.load(Ordering::Acquire)
    }

    fn can_stage(&self, caller_apic_id: impl FnOnce() -> u32) -> bool {
        self.phase.load(Ordering::Acquire) == PHASE_ARMED
            && !self.claimed.load(Ordering::Acquire)
            && self.caller_is_admitted_bsp(caller_apic_id)
    }

    fn exception_safe(vector: u64, cr2: u64, desc: &FramebufferDescriptor) -> bool {
        // Double fault (#DF) and machine check (#MC) run on untrusted state.
        if vector == 8 || vector == 18 {
            return false;
        }
        // Page fault (#PF) inside the framebuffer aperture must never retry MMIO writes.
        if vector == 14 {
            let end = desc.phys_addr.saturating_add(desc.size_bytes as u64);
            if cr2 >= desc.phys_addr && cr2 < end {
                return false;
            }
        }
        true
    }

    fn try_claim(
        &self,
        active_cr3: u64,
        desc: Option<&FramebufferDescriptor>,
        exception: Option<(u64, u64)>,
        caller_apic_id: impl FnOnce() -> u32,
    ) -> bool {
        if self.phase.load(Ordering::Acquire) != PHASE_ARMED {
            return false;
        }
        if !self.caller_is_admitted_bsp(caller_apic_id) {
            return false;
        }
        let Some(desc) = desc else {
            return false;
        };
        if desc.validate().is_err() {
            return false;
        }
        let cr3 = active_cr3 & CR3_ADDR_MASK;
        if cr3 == 0 || cr3 != self.expected_pml4.load(Ordering::Acquire) {
            return false;
        }
        if let Some((vector, cr2)) = exception {
            if !Self::exception_safe(vector, cr2, desc) {
                return false;
            }
        }
        if self.claimed.swap(true, Ordering::AcqRel) {
            return false;
        }
        self.phase.load(Ordering::Acquire) == PHASE_ARMED
    }
}

/// Attempt `lock` once with interrupts disabled, restoring `IrqState` on every exit.
pub fn try_with_lock_once<IrqState, R>(
    lock: &AtomicBool,
    disable_irqs: impl FnOnce() -> IrqState,
    restore_irqs: impl FnOnce(IrqState),
    body: impl FnOnce() -> R,
) -> Option<R> {
    let saved = disable_irqs();
    if lock
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        restore_irqs(saved);
        return None;
    }
    let out = body();
    lock.store(false, Ordering::Release);
    restore_irqs(saved);
    Some(out)
}

struct StageBuf {
    bytes: [u8; MAX_MESSAGE_BYTES + 1],
    len: usize,
}

/// Bounded allocation-free collector for multipart `raw_boot_message` + `halt_post_exit` sequences.
pub struct MultipartStage {
    lock: AtomicBool,
    inner: UnsafeCell<StageBuf>,
}

// SAFETY: mutable access to `inner` is serialized by `self.lock` via `try_with_lock_once`.
unsafe impl Sync for MultipartStage {}

impl MultipartStage {
    pub const fn new() -> Self {
        Self {
            lock: AtomicBool::new(false),
            inner: UnsafeCell::new(StageBuf {
                bytes: [0u8; MAX_MESSAGE_BYTES + 1],
                len: 0,
            }),
        }
    }

    /// Append a message fragment while `K` admission is armed on the BSP.
    pub fn stage<IrqState>(
        &self,
        admission: &RefusalAdmission,
        fragment: &[u8],
        caller_apic_id: impl FnOnce() -> u32,
        disable_irqs: impl FnOnce() -> IrqState,
        restore_irqs: impl FnOnce(IrqState),
    ) {
        if fragment.is_empty() || !admission.can_stage(caller_apic_id) {
            return;
        }
        let _ = try_with_lock_once(&self.lock, disable_irqs, restore_irqs, || {
            // SAFETY: exclusive ownership of `self.lock` is held with local IRQs masked.
            let stage = unsafe { &mut *self.inner.get() };
            let avail = stage.bytes.len().saturating_sub(stage.len);
            let take = fragment.len().min(avail);
            stage.bytes[stage.len..stage.len + take].copy_from_slice(&fragment[..take]);
            stage.len += take;
        });
    }

    /// Copy accumulated multipart bytes into `out`, or fall back to `fallback` if none were staged.
    pub fn copy_or_fallback<'a, IrqState>(
        &self,
        out: &'a mut [u8; MAX_MESSAGE_BYTES + 1],
        fallback: &'a [u8],
        disable_irqs: impl FnOnce() -> IrqState,
        restore_irqs: impl FnOnce(IrqState),
    ) -> &'a [u8] {
        let copied = try_with_lock_once(&self.lock, disable_irqs, restore_irqs, || {
            // SAFETY: exclusive ownership of `self.lock` is held with local IRQs masked.
            let stage = unsafe { &mut *self.inner.get() };
            let len = stage.len.min(out.len());
            if len == 0 {
                return 0;
            }
            out[..len].copy_from_slice(&stage.bytes[..len]);
            stage.len = 0;
            len
        })
        .unwrap_or(0);
        if copied > 0 {
            &out[..copied]
        } else {
            fallback
        }
    }
}

/// Format `args` into `buf` without heap allocation, returning the written byte count.
///
/// Passing a buffer of length `MAX_MESSAGE_BYTES + 1` lets [`paint_fatal_screen`]
/// detect overflow past [`MAX_MESSAGE_BYTES`] and render a visible truncation marker.
pub fn format_bounded(buf: &mut [u8], args: core::fmt::Arguments<'_>) -> usize {
    struct SliceWriter<'a> {
        buf: &'a mut [u8],
        used: usize,
    }
    impl core::fmt::Write for SliceWriter<'_> {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            let bytes = s.as_bytes();
            let avail = self.buf.len().saturating_sub(self.used);
            let take = bytes.len().min(avail);
            self.buf[self.used..self.used + take].copy_from_slice(&bytes[..take]);
            self.used += take;
            if take < bytes.len() {
                Err(core::fmt::Error)
            } else {
                Ok(())
            }
        }
    }
    let mut writer = SliceWriter { buf, used: 0 };
    let _ = core::fmt::write(&mut writer, args);
    writer.used
}

/// Claim fatal `K`-phase admission, attempt `fb_lock` once under disabled IRQs, and paint.
pub fn try_paint_fatal<IrqState>(
    admission: &RefusalAdmission,
    fb_lock: &AtomicBool,
    active_cr3: u64,
    desc: Option<FramebufferDescriptor>,
    exception: Option<(u64, u64)>,
    caller_apic_id: impl FnOnce() -> u32,
    disable_irqs: impl FnOnce() -> IrqState,
    restore_irqs: impl FnOnce(IrqState),
    raw_msg: &[u8],
    paint_locked: impl FnOnce(&FramebufferDescriptor, &[u8]) -> bool,
) -> bool {
    if !admission.try_claim(active_cr3, desc.as_ref(), exception, caller_apic_id) {
        return false;
    }
    let Some(desc) = desc else {
        return false;
    };
    try_with_lock_once(fb_lock, disable_irqs, restore_irqs, || {
        paint_locked(&desc, raw_msg)
    })
    .unwrap_or(false)
}

enum Token {
    Newline,
    Tab,
    Glyph(u8),
}

fn next_token(cursor: &mut &[u8]) -> Option<Token> {
    let (&first, rest) = cursor.split_first()?;
    if first == b'\r' {
        *cursor = if rest.first() == Some(&b'\n') {
            &rest[1..]
        } else {
            rest
        };
        return Some(Token::Newline);
    }
    if first == b'\n' {
        *cursor = rest;
        return Some(Token::Newline);
    }
    if first == b'\t' {
        *cursor = rest;
        return Some(Token::Tab);
    }
    if (0x20..=0x7E).contains(&first) {
        *cursor = rest;
        return Some(Token::Glyph(first));
    }
    if first < 0x80 {
        *cursor = rest;
        return Some(Token::Glyph(FALLBACK_BYTE));
    }
    match core::str::from_utf8(*cursor) {
        Ok(valid) => {
            let step = valid.chars().next().map_or(1, char::len_utf8);
            *cursor = &cursor[step..];
        }
        Err(err) if err.valid_up_to() > 0 => {
            let prefix = &cursor[..err.valid_up_to()];
            let step = core::str::from_utf8(prefix)
                .ok()
                .and_then(|s| s.chars().next())
                .map_or(1, char::len_utf8);
            *cursor = &cursor[step..];
        }
        Err(err) => {
            let step = err.error_len().unwrap_or(cursor.len()).max(1).min(cursor.len());
            *cursor = &cursor[step..];
        }
    }
    Some(Token::Glyph(FALLBACK_BYTE))
}

fn stamp_truncation(row_buf: &mut [u8; MAX_COLS], col: &mut usize, cols: usize) {
    let marker: &[u8] = if cols >= 4 { b"..." } else { b">" };
    if *col + marker.len() <= cols {
        row_buf[*col..*col + marker.len()].copy_from_slice(marker);
        *col += marker.len();
    } else {
        let start = cols - marker.len();
        row_buf[start..cols].copy_from_slice(marker);
        *col = cols;
    }
}

/// Wrap and bound `raw_msg` into at most `body_rows` lines of `cols` cells each.
///
/// Uses a single `[u8; MAX_COLS]` row buffer on the stack and returns
/// `(rows_emitted, truncated)`. Non-ASCII codepoints, invalid UTF-8 sequences,
/// and non-whitespace control bytes emit [`FALLBACK_BYTE`].
pub fn layout_message(
    raw_msg: &[u8],
    cols: usize,
    body_rows: usize,
    mut emit_row: impl FnMut(usize, &[u8]),
) -> (usize, bool) {
    let cols = cols.clamp(1, MAX_COLS);
    let body_rows = body_rows.clamp(1, MAX_BODY_ROWS);
    let input_capped = raw_msg.len() > MAX_MESSAGE_BYTES;
    let mut slice = if input_capped {
        &raw_msg[..MAX_MESSAGE_BYTES]
    } else {
        raw_msg
    };
    if !input_capped {
        if let Some(stripped) = slice.strip_suffix(b"\r\n") {
            slice = stripped;
        } else if let Some(stripped) = slice.strip_suffix(b"\n") {
            slice = stripped;
        } else if let Some(stripped) = slice.strip_suffix(b"\r") {
            slice = stripped;
        }
    }

    let mut row_buf = [b' '; MAX_COLS];
    let mut row = 0usize;
    let mut col = 0usize;
    let mut deferred_wrap = false;
    let mut overflowed = false;
    let mut cursor = slice;

    while let Some(token) = next_token(&mut cursor) {
        match token {
            Token::Newline => {
                if row + 1 >= body_rows {
                    overflowed = true;
                    break;
                }
                emit_row(row, &row_buf[..col]);
                row += 1;
                col = 0;
                deferred_wrap = false;
            }
            Token::Tab => {
                if deferred_wrap {
                    if row + 1 >= body_rows {
                        overflowed = true;
                        break;
                    }
                    emit_row(row, &row_buf[..col]);
                    row += 1;
                    col = 0;
                    deferred_wrap = false;
                }
                let spaces = (4 - (col % 4)).min(cols - col).max(1);
                for slot in &mut row_buf[col..col + spaces] {
                    *slot = b' ';
                }
                col += spaces;
                if col == cols {
                    deferred_wrap = true;
                }
            }
            Token::Glyph(byte) => {
                if deferred_wrap {
                    if row + 1 >= body_rows {
                        overflowed = true;
                        break;
                    }
                    emit_row(row, &row_buf[..col]);
                    row += 1;
                    col = 0;
                    deferred_wrap = false;
                }
                row_buf[col] = byte;
                col += 1;
                if col == cols {
                    deferred_wrap = true;
                }
            }
        }
    }

    let truncated = overflowed || input_capped;
    if truncated {
        let marker_len = if cols >= 4 { 3 } else { 1 };
        if !overflowed && col + marker_len > cols && row + 1 < body_rows {
            emit_row(row, &row_buf[..col]);
            row += 1;
            col = 0;
        }
        stamp_truncation(&mut row_buf, &mut col, cols);
    }

    if col > 0 || truncated {
        emit_row(row, &row_buf[..col]);
        (row + 1, truncated)
    } else {
        (row, false)
    }
}

fn draw_line_cells(
    hw: &mut FramebufferSurface<'_>,
    tile: &mut [u32; MAX_CELL_SIDE * MAX_CELL_SIDE],
    text_format: TextFormat,
    cell_side: usize,
    dst_x0: usize,
    dst_y: usize,
    fg_index: u8,
    line: &[u8],
) {
    let cell_words = cell_side * cell_side;
    for (col, &byte) in line.iter().enumerate() {
        let ch = if byte == FALLBACK_BYTE {
            '\u{FFFD}'
        } else {
            byte as char
        };
        let cell = Cell {
            ch,
            fg: fg_index,
            bg: BG_INDEX,
            bold: false,
        };
        if let Ok(mut cell_surf) = Surface::new(
            &mut tile[..cell_words],
            cell_side,
            cell_side,
            cell_side,
            text_format,
        ) {
            draw_cell(&mut cell_surf, 0, 0, cell_side, cell_side, &cell);
            let dst_x = dst_x0.saturating_add(col.saturating_mul(cell_side));
            hw.blit_rect(
                &tile[..cell_words],
                cell_side,
                cell_side,
                cell_side,
                dst_x,
                dst_y,
            );
        }
    }
}

/// Paint a bounded fatal refusal screen into `hw` using a 1 KiB stack cell tile.
///
/// Validates `desc` before writing, clears the visible window to [`BG_COLOR`]
/// without touching stride padding, and renders wrapped glyph cells through
/// `aios_text_render::draw_cell` + [`FramebufferSurface::blit_rect`].
pub fn paint_fatal_screen(
    hw: &mut FramebufferSurface<'_>,
    desc: &FramebufferDescriptor,
    raw_msg: &[u8],
) -> bool {
    if desc.validate().is_err() {
        return false;
    }
    hw.clear(BG_COLOR);
    if desc.width < GLYPH_W || desc.height < GLYPH_H {
        return true;
    }

    let (cell_side, margin_x, margin_y, line_gap) = if desc.width >= 640 && desc.height >= 240 {
        (16usize, 24usize, 24usize, 4usize)
    } else if desc.width >= 160 && desc.height >= 64 {
        (8usize, 8usize, 8usize, 2usize)
    } else {
        (8usize, 0usize, 0usize, 0usize)
    };

    let avail_w = desc.width.saturating_sub(margin_x.saturating_mul(2));
    let avail_h = desc.height.saturating_sub(margin_y.saturating_mul(2));
    let row_pitch = cell_side + line_gap;
    let cols = (avail_w / cell_side).min(MAX_COLS);
    let total_rows = avail_h.saturating_add(line_gap) / row_pitch;
    if cols == 0 || total_rows == 0 {
        return true;
    }

    let text_format = match desc.format {
        PixelFormat::Bgr => TextFormat::GOP_BGR,
        PixelFormat::Rgb => TextFormat::GOP_RGB,
    };
    let mut tile = [0u32; MAX_CELL_SIDE * MAX_CELL_SIDE];

    let (first_body_row, body_rows) = if total_rows >= 3 && cols >= HEADER_BYTES.len() {
        draw_line_cells(
            hw,
            &mut tile,
            text_format,
            cell_side,
            margin_x,
            margin_y,
            HEADER_FG_INDEX,
            HEADER_BYTES,
        );
        (1usize, (total_rows - 1).min(MAX_BODY_ROWS))
    } else {
        (0usize, total_rows.min(MAX_BODY_ROWS))
    };

    let _ = layout_message(raw_msg, cols, body_rows, |body_idx, line| {
        let screen_row = first_body_row + body_idx;
        let dst_y = margin_y.saturating_add(screen_row.saturating_mul(row_pitch));
        draw_line_cells(
            hw,
            &mut tile,
            text_format,
            cell_side,
            margin_x,
            dst_y,
            BODY_FG_INDEX,
            line,
        );
    });
    true
}
