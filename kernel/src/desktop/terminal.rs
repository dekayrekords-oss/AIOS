//! Text-mode terminal emulator for Phase 8 minimal desktop.
//!
//! Provides an in-memory character-cell framebuffer that emulates a VT-100-like
//! text terminal. The kernel logs its primary output to serial (COM1), but the
//! desktop terminal gives a visual, scrollable surface for the shell and
//! application windows.
//!
//! ## What is here, and what is not
//!
//! This module is deliberately thin. Everything that could be tested on the
//! host has been moved into the `aios-text-render` crate, which is compiled
//! `no_std` for `x86_64-unknown-uefi` and exercised by the host gate:
//!
//! | Concern | Where it lives now |
//! |---|---|
//! | Glyph shapes, palette, pixel packing | crate: `font`, `palette`, `surface` |
//! | Glyph scaling and cell drawing | crate: `terminal::draw_cell` |
//! | The cell grid, wrapping, scrolling, cursor | crate: `terminal::TextTerminal` |
//! | **The VT-100 byte parser** | crate: [`vt::Parser`] |
//! | Descriptor geometry and format mapping | crate: `framebuffer` |
//!
//! What remains platform-side is exactly what cannot be host-tested: the fixed
//! 80x25 grid as a `static`, the global instance, and the mapping from a
//! caller's framebuffer slice to a validated `Surface`.
//!
//! The parser used to live here and was wrong in a way nothing would have
//! caught: it ran on the first byte after `ESC` and reset there, so `ESC [ 2 J`
//! consumed `ESC` and `[` and then printed `2` and `J` as ordinary characters.
//! Every escape sequence degraded to visible text and none was ever applied.
//! It is now [`vt::Parser`], with the regression pinned by a host test.
//!
//! ## Synchronization contract
//!
//! The cell grid is mutable state shared by every CPU that can print, so it is
//! protected by one named, IRQ-masking lock: instance `vt.grid`, class `vt`,
//! **rank 5 — innermost**. The rank and its consequences are stated in
//! [`vt_policy`]. The six questions a lock like this has to answer:
//!
//! **1. Who may mutate terminal state.** Only [`init`], [`write_str`] and
//! [`write_byte`] — and each takes `vt.grid` for the whole mutation. The grid
//! is unreachable any other way: it lives *inside* the lock
//! (`IrqDiagSpinLock<Terminal, _>`), so there is no `&'static mut Terminal`
//! accessor and no way to name a cell without holding the guard. The previous
//! revision had exactly such an accessor, with `unsafe impl Sync` justified by
//! "the caller must not call these functions concurrently" — an invariant with
//! nothing behind it, and the reason this section exists.
//!
//! **2. Whether interrupt handlers can submit output.** Yes, and that is the
//! whole reason the lock masks interrupts: `flags_and_cli` runs before the
//! first diagnostic touch or spin, `restore_flags` on drop restores the
//! caller's saved IF rather than issuing a blanket `sti`. A CPU that takes a
//! tick mid-line therefore cannot deadlock against itself.
//!
//! The lock is **not re-entrant**, deliberately. A recursive acquisition is
//! reported and fatal under `DIAG` (`[LOCK:FATAL] recursive lock=vt.grid
//! owner=<cpu>`, then halt); in a plain release build recursion detection is
//! compiled out, so a recursive acquisition **spins forever instead**. The
//! rule is load-bearing in both builds: **nothing may call [`write_str`],
//! [`write_byte`], [`render`] or [`cursor_pos`] while `vt.grid` is already
//! held** — in particular the panic path must not draw to the desktop terminal
//! from inside a locked scope.
//!
//! **3. How render snapshots are produced.** [`render`] copies the grid into a
//! stack-local snapshot *under* `vt.grid`, releases the lock, and only then
//! draws. The drawn frame is a coherent point-in-time view: never a mix of two
//! frames, and possibly one write behind. The copy is the only thing the lock
//! covers, so the lock is held for an 8 000-byte copy and not for the ~1 MB of
//! pixel writes that follow it.
//!
//! **4. Lock ordering and allocation rules.** `vt.grid` is rank 5, strictly
//! above `console` (4), so `console` → `vt` is legal and `vt` → `console` is
//! not. That is the same statement as: **nothing logs, prints or allocates
//! while `vt.grid` is held.** Neither [`put_byte`](Terminal::put_byte) nor
//! [`render`] allocates or prints — the escape parser accumulates into a fixed
//! array — so the input path is heap-free and usable before the allocator
//! exists.
//!
//! **5. How concurrent output avoids lost or torn state.** By mutual
//! exclusion: one `write_byte` is one critical section, so two CPUs printing
//! cannot interleave *within* a cell, and a byte is never lost — it is either
//! wholly applied or still spinning for the lock. What mutual exclusion does
//! **not** give is atomicity across a *line*: two CPUs calling `write_str`
//! produce one caller's whole string and then the other's, not interleaved
//! characters. A caller that needs line integrity must hold something of its
//! own across the whole line.
//!
//! **6. Rendering is outside the hardware lock.** [`render`] writes ordinary
//! memory and takes **no device lock**. The device lock belongs to whoever
//! owns the device — on the graphics lane that is `graphics::with_surface`,
//! whose rules G1-G3 say, in its own words:
//!
//! * **G1 — no logging under the lock.** Never call `kprintln!` or any console
//!   print while holding it.
//! * **G2 — no heap allocation under the lock.** Render into an offscreen
//!   buffer first, then enter the lock only for the transfer.
//! * **G3 — interrupts are disabled** around the acquisition.
//!
//! `vt.grid` and `with_surface` are **never nested**: `render` returns with
//! `vt.grid` already released, and only then does the caller take the device
//! lock to blit. Neither lock is held while the other is, so the two unnamed
//! device locks and this ranked one cannot form a cycle.

#![allow(dead_code)]

use core::sync::atomic::{AtomicBool, Ordering};

use aios_text_render::vt::{Control, Csi, EraseMode, Event, Parser, Sgr};
use aios_text_render::{
    draw_grid_with, AdapterError, Cell as RenderCell, Surface, Target, DEFAULT_BG, DEFAULT_FG,
};

use crate::desktop::vt_policy;
use crate::lock_src::KernelLock;
use crate::sync_diag::IrqDiagSpinLock;

/// Default terminal dimensions.
pub const TERM_COLS: usize = 80;
pub const TERM_ROWS: usize = 25;

/// Cell attributes (8-bit color encoded in lower nibble).
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct Cell {
    pub ch: u8,
    pub fg: u8,
    pub bg: u8,
    pub bold: bool,
}

/// A simple scrolling terminal backed by a fixed-size cell grid.
pub struct Terminal {
    cells: [Cell; TERM_COLS * TERM_ROWS],
    cursor_x: usize,
    cursor_y: usize,
    fg: u8,
    bg: u8,
    bold: bool,
    parser: Parser,
}

impl Terminal {
    pub const fn new() -> Self {
        Self {
            cells: [Cell {
                ch: 0,
                fg: DEFAULT_FG,
                bg: DEFAULT_BG,
                bold: false,
            }; TERM_COLS * TERM_ROWS],
            cursor_x: 0,
            cursor_y: 0,
            fg: DEFAULT_FG,
            bg: DEFAULT_BG,
            bold: false,
            parser: Parser::new(),
        }
    }

    pub fn width(&self) -> usize {
        TERM_COLS
    }
    pub fn height(&self) -> usize {
        TERM_ROWS
    }

    fn cell_index(&self, x: usize, y: usize) -> usize {
        y * TERM_COLS + x
    }

    /// Clear the screen to background color and reset cursor.
    pub fn clear(&mut self) {
        let bg = self.bg;
        for cell in self.cells.iter_mut() {
            *cell = Cell {
                ch: b' ',
                fg: DEFAULT_FG,
                bg,
                bold: false,
            };
        }
        self.cursor_x = 0;
        self.cursor_y = 0;
        self.fg = DEFAULT_FG;
        self.bg = DEFAULT_BG;
        self.bold = false;
    }

    /// Write a single byte to the terminal.
    ///
    /// Allocates nothing and prints nothing, so it is safe on the input path
    /// and inside a device lock.
    pub fn put_byte(&mut self, byte: u8) {
        match self.parser.feed(byte) {
            Event::Print(b) => self.put_char(b),
            Event::Control(Control::LineFeed) => self.newline(),
            Event::Control(Control::CarriageReturn) => self.cursor_x = 0,
            Event::Control(Control::Tab) => {
                self.cursor_x = (self.cursor_x / 8 + 1) * 8;
                if self.cursor_x >= TERM_COLS {
                    self.newline();
                }
            }
            Event::Control(Control::Backspace) => {
                self.cursor_x = self.cursor_x.saturating_sub(1);
            }
            Event::Csi(csi) => self.apply_csi(csi),
            // Part of a sequence still being accumulated, or one outside the
            // supported subset. Either way there is nothing to do with this
            // byte alone.
            Event::Ignore => {}
        }
    }

    /// Store one printable byte in a cell, wrapping and scrolling first.
    fn put_char(&mut self, byte: u8) {
        if self.cursor_x >= TERM_COLS {
            self.newline();
        }
        if self.cursor_y >= TERM_ROWS {
            self.scroll_up();
        }
        let idx = self.cell_index(self.cursor_x, self.cursor_y);
        self.cells[idx] = Cell {
            ch: byte,
            fg: self.fg,
            bg: self.bg,
            bold: self.bold,
        };
        self.cursor_x += 1;
    }

    fn newline(&mut self) {
        self.cursor_x = 0;
        self.cursor_y += 1;
        if self.cursor_y >= TERM_ROWS {
            self.scroll_up();
        }
    }

    fn scroll_up(&mut self) {
        for y in 1..TERM_ROWS {
            for x in 0..TERM_COLS {
                let src = self.cell_index(x, y);
                let dst = self.cell_index(x, y - 1);
                self.cells[dst] = self.cells[src];
            }
        }
        // Clear the last row.
        for x in 0..TERM_COLS {
            let idx = self.cell_index(x, TERM_ROWS - 1);
            self.cells[idx] = Cell {
                ch: b' ',
                fg: DEFAULT_FG,
                bg: self.bg,
                bold: false,
            };
        }
        self.cursor_y = TERM_ROWS - 1;
    }

    /// Apply a parsed sequence. **Clamping to the grid happens here**, because
    /// this is the layer that knows the screen size; the parser reports
    /// unclamped, already-defaulted coordinates.
    ///
    /// Erasing follows the standard rather than [`clear`](Self::clear): `CSI 2 J`
    /// erases the display without homing the cursor and without touching the
    /// current attributes, where `clear` does all three. `clear` keeps its
    /// original meaning because `init` uses it.
    fn apply_csi(&mut self, csi: Csi) {
        match csi {
            Csi::CursorPosition { row, col } => {
                self.cursor_y = row.min(TERM_ROWS - 1);
                self.cursor_x = col.min(TERM_COLS - 1);
            }
            Csi::CursorUp(n) => {
                self.cursor_y = self.cursor_y.saturating_sub(n);
            }
            Csi::CursorDown(n) => {
                self.cursor_y = self.cursor_y.saturating_add(n).min(TERM_ROWS - 1);
            }
            Csi::CursorForward(n) => {
                self.cursor_x = self.cursor_x.saturating_add(n).min(TERM_COLS - 1);
            }
            Csi::CursorBack(n) => {
                self.cursor_x = self.cursor_x.saturating_sub(n);
            }
            Csi::EraseDisplay(EraseMode::ToEnd) => {
                for y in self.cursor_y..TERM_ROWS {
                    let from = if y == self.cursor_y { self.cursor_x } else { 0 };
                    for x in from..TERM_COLS {
                        let idx = self.cell_index(x, y);
                        self.cells[idx].ch = b' ';
                    }
                }
            }
            Csi::EraseDisplay(EraseMode::All) => {
                for cell in self.cells.iter_mut() {
                    cell.ch = b' ';
                }
            }
            Csi::EraseLine(EraseMode::ToEnd) => {
                for x in self.cursor_x..TERM_COLS {
                    let idx = self.cell_index(x, self.cursor_y);
                    self.cells[idx].ch = b' ';
                }
            }
            Csi::EraseLine(EraseMode::All) => {
                for x in 0..TERM_COLS {
                    let idx = self.cell_index(x, self.cursor_y);
                    self.cells[idx].ch = b' ';
                }
            }
            // Modes this subset does not implement (e.g. erase-to-start) are
            // left alone rather than guessed at.
            Csi::EraseDisplay(EraseMode::Unsupported(_))
            | Csi::EraseLine(EraseMode::Unsupported(_)) => {}
            Csi::Sgr(sgr) => self.apply_sgr(sgr),
        }
    }

    fn apply_sgr(&mut self, sgr: Sgr) {
        for p in sgr.params() {
            match p {
                0 => {
                    self.fg = DEFAULT_FG;
                    self.bg = DEFAULT_BG;
                    self.bold = false;
                }
                1 => self.bold = true,
                22 => self.bold = false,
                30..=37 => self.fg = (p - 30) as u8,
                39 => self.fg = DEFAULT_FG,
                40..=47 => self.bg = (p - 40) as u8,
                49 => self.bg = DEFAULT_BG,
                _ => {}
            }
        }
    }

    /// Write a string to the terminal.
    pub fn write_str(&mut self, s: &str) {
        for byte in s.as_bytes() {
            self.put_byte(*byte);
        }
    }

    /// Read the current cell grid (for framebuffer rendering).
    pub fn cells(&self) -> &[Cell] {
        &self.cells
    }

    /// Get the cursor position.
    pub fn cursor_pos(&self) -> (usize, usize) {
        (self.cursor_x, self.cursor_y)
    }

    /// Convert one byte-per-cell entry into the renderer's character-per-cell
    /// form.
    ///
    /// The cell stores a byte; the renderer stores a `char`. For ASCII the
    /// widening is exact. A byte >= 0x80 becomes a Latin-1 character, which has
    /// no glyph, so it draws as the fallback box rather than as whatever byte
    /// happened to be there.
    fn render_cell(src: &Cell) -> RenderCell {
        RenderCell {
            ch: src.ch as char,
            fg: src.fg,
            bg: src.bg,
            bold: src.bold,
        }
    }
}

impl Default for Terminal {
    fn default() -> Self {
        Self::new()
    }
}

/// The global terminal instance for the desktop.
///
/// The grid lives **inside** the lock rather than beside it. That is the
/// difference between "this data is protected" and "this data is documented as
/// protected": there is no accessor that hands out a `&mut Terminal`, so a
/// caller cannot reach the cells without going through the guard, and the
/// compiler enforces the exclusivity the previous `UnsafeCell` version only
/// asserted in a comment.
///
/// The instance is named `vt.grid` for `sync_diag`'s registry, which is what
/// lets a timeout report name the current owner and what the always-on order
/// check walks. See [`vt_policy`] for its rank.
static TERMINAL: IrqDiagSpinLock<Terminal, KernelLock> =
    IrqDiagSpinLock::new_named(vt_policy::VT_INSTANCE, Terminal::new());

/// Whether the desktop terminal has been brought up.
///
/// A bring-up gate, not a synchronization device: writes before [`init`] are
/// dropped on purpose (there is no screen to draw them on yet), and the flag
/// carries no data — the lock is what serializes the grid. `init` publishes it
/// with `Release` after the clear has completed, and the writers read it with
/// `Acquire`, so a writer that observes `true` also observes the cleared grid.
static INITIALIZED: AtomicBool = AtomicBool::new(false);

/// Whether the terminal is up and may be written to.
#[inline]
fn ready() -> bool {
    INITIALIZED.load(Ordering::Acquire)
}

/// The snapshot budget, pinned against [`vt_policy::VT_SNAPSHOT_BYTES`].
///
/// `Cell` is `#[repr(C)]` with three `u8`s and a `bool`, so it is 4 bytes and
/// one screen of cells is 8 000 — the number `render` puts on the stack. Both
/// asserts are compile-time: a field added to `Cell`, or a change to the grid
/// size, fails the build here rather than quietly growing the frame by
/// kilobytes. `vt_policy` states the same number independently so the host
/// test can check it without this module's dependencies.
const _: () = assert!(core::mem::size_of::<Cell>() == 4);
const _: () =
    assert!(TERM_COLS * TERM_ROWS * core::mem::size_of::<Cell>() == vt_policy::VT_SNAPSHOT_BYTES);

/// Initialize the desktop terminal (clears screen).
pub fn init() {
    {
        let mut term = TERMINAL.lock();
        term.clear();
    }
    // Published only after the clear: a writer that sees this also sees the
    // cleared grid.
    INITIALIZED.store(true, Ordering::Release);
}

/// Write bytes to the global terminal.
///
/// One critical section for the whole string, so a concurrent writer cannot
/// interleave characters into the middle of it.
pub fn write_str(s: &str) {
    if !ready() {
        return;
    }
    TERMINAL.lock().write_str(s);
}

/// Write a single byte to the global terminal.
pub fn write_byte(byte: u8) {
    if !ready() {
        return;
    }
    TERMINAL.lock().put_byte(byte);
}

/// Get the cursor position of the global terminal.
///
/// Taken under the lock rather than mirrored into a lock-free atomic: the hold
/// is a handful of instructions, and a mirror would be a second source of
/// truth that can disagree with the grid it describes. Before [`init`] this
/// reports the freshly-constructed cursor, `(0, 0)`.
pub fn cursor_pos() -> (usize, usize) {
    TERMINAL.lock().cursor_pos()
}

/// Render the terminal into a caller-owned buffer described by `target`.
///
/// `target` carries the framebuffer's width, height, **stride** and
/// **pixel format** — the facts a `FramebufferDescriptor` reports. They are not
/// optional and not defaulted: an earlier revision of this function took only
/// `(framebuffer, width, height)` and passed `stride = width` with a hardcoded
/// `PixelFormat::Bgra8888` into the renderer, so a descriptor with alignment
/// padding, or with the firmware's `Bgr`/`Rgb` format, was silently ignored by
/// the only code that wrote pixels. Building the target from the descriptor is
/// the whole point:
///
/// ```ignore
/// let target = match desc.format {
///     graphics::PixelFormat::Bgr => Target::gop_bgr(desc.width, desc.height, desc.stride),
///     graphics::PixelFormat::Rgb => Target::gop_rgb(desc.width, desc.height, desc.stride),
/// };
/// if let Err(e) = desktop::terminal::render(&mut buf, target) {
///     kprintln!("[TERM] render refused: {:?}", e);
/// }
/// ```
///
/// The buffer is **ordinary memory**, never MMIO: a `&mut [u32]` over device
/// memory is already unsound to construct, which is what keeps a device address
/// out of the renderer. Render offscreen, then copy into the device under the
/// device owner's lock.
///
/// Returns `Err` rather than drawing a partial or corrupted image when the
/// buffer and the target disagree; the caller should log the result **outside**
/// any device lock (rule G1).
///
/// # Two phases, and why
///
/// Phase 1 copies the grid into a stack-local snapshot under `vt.grid`; phase 2
/// releases the lock and draws from the copy. So the frame is coherent (no
/// writer can land between two cells of it) without the lock being held across
/// the ~1 MB of pixel writes — which matters because `vt.grid` masks
/// interrupts, and an IRQ-context writer blocked behind a full redraw would
/// delay the timer.
///
/// The snapshot is 8 000 bytes of the 64 KiB kernel stack, asserted at
/// compile time above. It is not materialised as `[RenderCell; _]`, which would
/// be 16 000 — one cell is converted at a time inside the closure instead.
///
/// The frame is a point-in-time view and may be one write behind a concurrent
/// [`write_str`]. That is the intended semantics of a snapshot, not a defect.
pub fn render(framebuffer: &mut [u32], target: Target) -> Result<(), AdapterError> {
    if !ready() {
        return Ok(());
    }

    // Phase 1: coherent snapshot, under the lock, and only the copy.
    let mut snapshot = [Cell::default(); TERM_COLS * TERM_ROWS];
    {
        let term = TERMINAL.lock();
        let cells = term.cells();
        for (dst, src) in snapshot.iter_mut().zip(cells.iter()) {
            *dst = *src;
        }
    }

    // Phase 2: no lock held. `Surface::new` may refuse the geometry, and
    // returning that error here cannot leak a guard.
    let mut surface = Surface::new(
        framebuffer,
        target.width,
        target.height,
        target.stride,
        target.format,
    )?;
    draw_grid_with(&mut surface, TERM_COLS, TERM_ROWS, |x, y| {
        Terminal::render_cell(&snapshot[y * TERM_COLS + x])
    })
}
