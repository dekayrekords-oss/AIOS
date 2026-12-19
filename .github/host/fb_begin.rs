//! Host-only regression for the framebuffer console's three `begin` refusals.
//!
//! The runner extracts the console's own state and entry points at the pinned
//! revision:
//!
//!   AIOS_FB_BEGIN_PATH <- sed of kernel/src/input/fb.rs
//!     (`COLS`, `ROWS`, `PresentationTimings`, `Cons`, `ConsCell`, `CONS`,
//!      `cons`, `presentation_stats`, `offscreen_buffer`, `begin`, `stop`)
//!
//! `begin` is the kernel's own function, included verbatim, and so is the state
//! it touches and the `offscreen_buffer` it allocates through. The layout code
//! (`graphics::viewport`) and the descriptor's type (`graphics::framebuffer`)
//! are the real modules. Stand-ins are only the seams the kernel reaches
//! through: the two external crates' terminal types (`TextTerminal`,
//! `LineEdit`, `Damage`), the device paint (`present`) and the GOP handoff's
//! answer (`crate::graphics::descriptor`).
//!
//! `begin` has a fourth refusal arm: `offscreen_buffer` could not reserve the
//! console's buffer. It is not driven here, because it needs the allocator to
//! refuse; the launch-recovery fixture drives it with the same extracted
//! `offscreen_buffer`.
//!
//! One seam is not the kernel's. `Viewport::compute` caps the console's buffer
//! at 80*16 by 24*16 pixels for the fixed 80x24 grid, so the real
//! `required_buffer_words` can never overflow and `begin`'s third refusal arm
//! cannot be reached in the product. The wrapper below hands `begin` a legal
//! value of the real public struct whose `pix_w * pix_h` overflows, and the
//! real method refuses it. Every other path runs the real layout code.
//!
//! The screens this fixture stages are the product's own keepers: the GOP
//! handoff calls `FramebufferDescriptor::validate` before it stores a
//! descriptor, so `begin` is never handed one that failed it. The tests check
//! that each staged screen passes, and that each fault the handoff refuses
//! carries the error that names it. The stand-in paint records the transfer
//! through the real `PresentationStats::record_transfer`, as the real paint
//! does once a blit lands, so the counts the console publishes are the real
//! arithmetic.
//!
//! Not covered: the raster path (the real `present` is not extracted, so an
//! RGB32 screen is started and named, not rendered) and the opt-in timing
//! surface: its two fields are touched only by `present`, by the three timing
//! accessors and by the console's own initializer, and none of those is
//! extracted here.
//!
//! Run with `--test-threads=1`: the console is one global, as in the kernel.

extern crate alloc;

use std::cell::RefCell;

#[path = "../../kernel/src/graphics/framebuffer.rs"]
mod framebuffer;
#[path = "../../kernel/src/graphics/viewport.rs"]
mod viewport;

// `$crate::` is required: a bare function name in a macro_rules! body resolves
// where the macro is *used* (inside `fb`), not where it is defined.
#[macro_export]
macro_rules! kprintln {
    ($($arg:tt)*) => {{
        $crate::record_line(::std::format!($($arg)*));
    }};
}

/// What one test stages for the console: the descriptor the GOP handoff left
/// stored, the one seam the real layout cannot produce on its own, and what
/// the console printed and painted.
#[derive(Default)]
struct Machine {
    desc: Option<framebuffer::FramebufferDescriptor>,
    overflow_words: bool,
    lines: Vec<String>,
    presents: Vec<(usize, usize)>,
}

thread_local! {
    static MACHINE: RefCell<Machine> = RefCell::new(Machine::default());
}

fn machine<T>(f: impl FnOnce(&mut Machine) -> T) -> T {
    MACHINE.with(|m| f(&mut m.borrow_mut()))
}

fn record_line(line: String) {
    machine(|m| m.lines.push(line));
}

fn record_present(cols: usize, rows: usize) {
    machine(|m| m.presents.push((cols, rows)));
}

mod graphics {
    use super::framebuffer::FramebufferDescriptor;

    /// The GOP handoff's one answer to the console: what it stored, or nothing.
    pub fn descriptor() -> Option<FramebufferDescriptor> {
        super::machine(|m| m.desc)
    }
}

mod fb {
    use core::cell::UnsafeCell;

    use super::framebuffer::{FramebufferDescriptor, FramebufferError, PixelFormat};
    use super::viewport::{GridMargins, PresentationStats, ViewportError};
    use super::{machine, Machine};

    /// Stand-in for `aios_text_render::TextTerminal`: `begin` only resets it,
    /// colours it and writes the banner.
    pub struct TextTerminal<const C: usize, const R: usize> {
        grid: (usize, usize),
        resets: u32,
        colors: (u8, u8),
        text: String,
    }

    impl<const C: usize, const R: usize> TextTerminal<C, R> {
        pub const fn new() -> Self {
            Self {
                grid: (C, R),
                resets: 0,
                colors: (0, 0),
                text: String::new(),
            }
        }

        pub fn reset(&mut self) {
            self.resets += 1;
            self.text.clear();
        }

        pub fn set_colors(&mut self, fg: u8, bg: u8) {
            self.colors = (fg, bg);
        }

        pub fn write_str(&mut self, s: &str) {
            self.text.push_str(s);
        }
    }

    /// Stand-in for `aios_ps2kbd::LineEdit`: `begin` only clears it.
    pub struct LineEdit<const C: usize, const R: usize> {
        grid: (usize, usize),
        clears: u32,
    }

    impl<const C: usize, const R: usize> LineEdit<C, R> {
        pub const fn new() -> Self {
            Self {
                grid: (C, R),
                clears: 0,
            }
        }

        pub fn clear(&mut self) {
            self.clears += 1;
        }
    }

    /// Stand-in for `aios_ps2kbd::Damage`: `begin` only ever asks for the full
    /// grid.
    pub struct Damage {
        cols: usize,
        rows: usize,
    }

    impl Damage {
        pub fn full(cols: usize, rows: usize) -> Self {
            Self { cols, rows }
        }
    }

    /// Stand-in for the real paint: a refusal must never reach it, a start
    /// reaches it once with the full grid, and it leaves the border drawn and
    /// the transfer recorded as the real blit does.
    fn present(c: &mut Cons, dmg: Damage) {
        super::record_present(dmg.cols, dmg.rows);
        // A first paint is a full blit of the console area, and on these
        // descriptors nothing is clipped, so the device's count is the area's
        // own pixel count.
        let vp = c.vp.expect("begin paints only after it stored a layout");
        c.stats
            .record_transfer(vp.layout.pix_w * vp.layout.pix_h, true);
        c.bordered = true;
    }

    /// The real layout behind the one seam described in the crate docs.
    #[derive(Clone, Copy)]
    pub struct Viewport {
        pub scale: usize,
        pub offset_x: usize,
        pub offset_y: usize,
        layout: super::viewport::Viewport,
    }

    impl Viewport {
        pub fn compute(
            screen_w: usize,
            screen_h: usize,
            stride: usize,
            cols: usize,
            rows: usize,
            margins: GridMargins,
            max_scale: usize,
        ) -> Result<Self, ViewportError> {
            let layout = super::viewport::Viewport::compute(
                screen_w, screen_h, stride, cols, rows, margins, max_scale,
            )?;
            let layout = if machine(|m| m.overflow_words) {
                super::viewport::Viewport {
                    pix_w: usize::MAX,
                    pix_h: 2,
                    ..layout
                }
            } else {
                layout
            };
            Ok(Self {
                scale: layout.scale,
                offset_x: layout.offset_x,
                offset_y: layout.offset_y,
                layout,
            })
        }

        pub fn required_buffer_words(&self) -> Result<usize, ViewportError> {
            self.layout.required_buffer_words()
        }
    }

    include!(env!("AIOS_FB_BEGIN_PATH"));

    /// A descriptor the product's own rules accept (`geometry_fits` and
    /// `validate`): the desktop layout needs 514x404, the console grid 640x192.
    fn descriptor(width: usize, height: usize) -> FramebufferDescriptor {
        descriptor_as(width, height, PixelFormat::Bgr)
    }

    /// The same keeper in whichever of the two 32-bit formats the handoff read.
    fn descriptor_as(width: usize, height: usize, format: PixelFormat) -> FramebufferDescriptor {
        FramebufferDescriptor::new(
            width,
            height,
            width,
            format,
            0x1000_0000,
            width * height * 4,
        )
    }

    /// A console and a machine as the kernel's own `stop` leaves them, minus
    /// the offscreen buffer so no test sees another's allocation.
    fn fresh() {
        machine(|m| *m = Machine::default());
        stop();
        let c = cons();
        c.off = None;
    }

    /// What a running console leaves behind, so a later refusal can be shown
    /// to move nothing but the three fields its arm resets.
    struct Running {
        lines: usize,
        presents: usize,
        buffer: *const u32,
        words: usize,
        stats: PresentationStats,
    }

    fn start_line(fmt: &str, scale: usize, offset: (usize, usize)) -> String {
        format!(
            "[KBD] fb 80x24 cells fmt={fmt} scale={scale} at ({},{})",
            offset.0, offset.1
        )
    }

    /// From a clean machine and console, start the console on a framebuffer it
    /// fits and check it really runs.
    fn started(
        width: usize,
        height: usize,
        format: PixelFormat,
        scale: usize,
        offset: (usize, usize),
    ) -> Running {
        fresh();
        machine(|m| {
            m.desc = Some(descriptor_as(width, height, format));
            m.overflow_words = false;
        });
        // The stand-ins live in the console's one global, so count from here: a
        // later `begin` in the same process resets the terminal a second time.
        let resets = cons().term.resets;
        let clears = cons().edit.clears;
        let stats = cons().stats;
        begin();
        let c = cons();
        assert!(c.on, "the fixture must reach a running console");
        assert!(c.bordered, "a full first paint leaves the border drawn");
        let vp = c.vp.expect("a running console has a layout");
        assert_eq!(
            (vp.scale, vp.offset_x, vp.offset_y),
            (scale, offset.0, offset.1)
        );
        let buffer = c.off.as_ref().expect("a running console has its buffer");
        let words = vp
            .required_buffer_words()
            .expect("a real layout never overflows");
        assert_eq!(buffer.len(), words);
        assert_eq!(c.term.grid, (COLS, ROWS));
        assert_eq!(c.edit.grid, (COLS, ROWS));
        assert_eq!(c.term.resets, resets + 1);
        assert_eq!(c.term.colors, (11, 0));
        assert_eq!(c.term.text, "AIOS kbd console - i8042 set 1 poll\n");
        assert_eq!(c.edit.clears, clears + 1);
        // The first paint is one full blit of the console area: the real
        // `record_transfer` counts it as a full redraw, four bytes a pixel,
        // and no partial blit.
        let expected_stats = PresentationStats {
            full_redraws: stats.full_redraws + 1,
            partial_blits: stats.partial_blits,
            pixels_transferred: stats.pixels_transferred + words,
            bytes_transferred: stats.bytes_transferred + words * 4,
        };
        let running = Running {
            lines: machine(|m| m.lines.len()),
            presents: machine(|m| m.presents.len()),
            buffer: buffer.as_ptr(),
            words,
            stats: expected_stats,
        };
        assert!(presentation_stats().is_some());
        assert_eq!(presentation_stats(), Some(expected_stats));
        assert_eq!(machine(|m| m.presents.clone()), vec![(COLS, ROWS)]);
        let expected_format = match format {
            PixelFormat::Bgr => "BGR32",
            PixelFormat::Rgb => "RGB32",
        };
        assert_eq!(
            machine(|m| m.lines.clone()),
            vec![start_line(expected_format, scale, offset)]
        );
        running
    }

    /// What every refusal arm leaves: the console as `stop` leaves it.
    fn assert_off() {
        let c = cons();
        assert!(!c.on);
        assert!(c.vp.is_none());
        assert!(!c.bordered);
        assert!(presentation_stats().is_none());
    }

    /// A refusal paints nothing, prints only `expected`, and keeps the buffer
    /// it already had.
    fn assert_nothing_moved(running: &Running, expected: Vec<String>) {
        assert!(machine(|m| m.presents[running.presents..].is_empty()));
        assert_eq!(machine(|m| m.lines[running.lines..].to_vec()), expected);
        let c = cons();
        let buffer = c.off.as_ref().expect("a refusal keeps the buffer it had");
        assert_eq!(buffer.as_ptr(), running.buffer);
        assert_eq!(buffer.len(), running.words);
        // A refusal records no transfer either.
        assert_eq!(c.stats, running.stats);
    }

    #[test]
    fn a_machine_with_no_framebuffer_leaves_the_console_off() {
        // A first `begin` on a headless machine: nothing allocated, nothing said.
        fresh();
        begin();
        assert_off();
        assert!(cons().off.is_none());
        assert!(machine(|m| m.presents.is_empty()));
        assert!(machine(|m| m.lines.is_empty()));

        // The same call over a running console turns it off.
        let running = started(1280, 800, PixelFormat::Bgr, 2, (0, 208));
        machine(|m| m.desc = None);
        begin();
        assert_off();
        assert_nothing_moved(&running, Vec::new());
    }

    #[test]
    fn a_screen_the_console_cannot_hold_is_refused_and_named() {
        // The console's refusal is the second line. The first is the GOP
        // handoff's: `read_keeper` calls `validate` before it stores a
        // descriptor, so `begin` is never handed one that failed it. Every
        // screen staged here is one the handoff keeps, with the page count the
        // boot log prints for the extent it maps.
        let staged: [(usize, usize, u64); 4] = [
            (1280, 800, 1000),
            (640, 480, 300),
            (600, 480, 282),
            (639, 480, 300),
        ];
        for (width, height, pages) in staged {
            let desc = descriptor(width, height);
            assert_eq!(desc.validate(), Ok(()));
            assert_eq!(desc.required_bytes(), Ok(width * height * 4));
            assert_eq!(desc.page_count(), pages);
        }
        // The faults it refuses instead, each with the error that names it.
        let keeper = descriptor(1280, 800);
        assert_eq!(
            FramebufferDescriptor { width: 0, ..keeper }.validate(),
            Err(FramebufferError::ZeroDimension)
        );
        assert_eq!(
            FramebufferDescriptor {
                height: 0,
                ..keeper
            }
            .validate(),
            Err(FramebufferError::ZeroDimension)
        );
        assert_eq!(
            FramebufferDescriptor {
                stride: 1279,
                ..keeper
            }
            .validate(),
            Err(FramebufferError::StrideSmallerThanWidth)
        );
        assert_eq!(
            FramebufferDescriptor {
                phys_addr: 0,
                ..keeper
            }
            .validate(),
            Err(FramebufferError::NullAddress)
        );
        assert_eq!(
            FramebufferDescriptor {
                phys_addr: u64::MAX,
                ..keeper
            }
            .validate(),
            Err(FramebufferError::AddressOverflow)
        );

        // 514..639 px wide is a screen the desktop fits and 80 columns do not.
        for width in [600, 639] {
            let line = format!(
                "[KBD] fb layout refused: DisplayTooSmall {{ screen_w: {width}, \
                 screen_h: 480, min_w: 640, min_h: 192 }}"
            );

            fresh();
            machine(|m| m.desc = Some(descriptor(width, 480)));
            begin();
            assert_off();
            assert!(cons().off.is_none());
            assert!(machine(|m| m.presents.is_empty()));
            assert_eq!(machine(|m| m.lines.clone()), vec![line.clone()]);

            let running = started(1280, 800, PixelFormat::Bgr, 2, (0, 208));
            machine(|m| m.desc = Some(descriptor(width, 480)));
            begin();
            assert_off();
            assert_nothing_moved(&running, vec![line]);
        }
    }

    #[test]
    fn a_buffer_size_that_overflows_leaves_the_console_off_silently() {
        // The handoff's size rule: the extent is stride * 4 * height, so a
        // padded stride needs the padding rows' bytes too, and a buffer one row
        // short is refused with both numbers.
        let padded =
            FramebufferDescriptor::new(1280, 800, 1288, PixelFormat::Bgr, 0x1000_0000, 4_096_000);
        assert_eq!(padded.bytes_per_pixel(), 4);
        assert_eq!(padded.required_bytes(), Ok(1288 * 4 * 800));
        assert_eq!(
            padded.validate(),
            Err(FramebufferError::BufferSizeTooSmall {
                required: 1288 * 4 * 800,
                actual: 4_096_000,
            })
        );
        // The same padded stride with the extent it claims is a keeper.
        let kept = FramebufferDescriptor::new(
            1280,
            800,
            1288,
            PixelFormat::Bgr,
            0x1000_0000,
            1288 * 4 * 800,
        );
        assert_eq!(kept.validate(), Ok(()));
        // One row short of the visible extent.
        let short = FramebufferDescriptor::new(
            1280,
            800,
            1280,
            PixelFormat::Bgr,
            0x1000_0000,
            4_096_000 - 1280 * 4,
        );
        assert_eq!(
            short.validate(),
            Err(FramebufferError::BufferSizeTooSmall {
                required: 4_096_000,
                actual: 4_090_880,
            })
        );
        // Both overflow sites of `required_bytes`: the row, then the extent.
        let row = FramebufferDescriptor::new(
            usize::MAX / 2,
            2,
            usize::MAX / 2,
            PixelFormat::Bgr,
            0x1000_0000,
            4096,
        );
        assert_eq!(row.validate(), Err(FramebufferError::ArithmeticOverflow));
        let extent = FramebufferDescriptor::new(
            usize::MAX / 4,
            2,
            usize::MAX / 4,
            PixelFormat::Bgr,
            0x1000_0000,
            4096,
        );
        assert_eq!(extent.validate(), Err(FramebufferError::ArithmeticOverflow));

        // What the seam hands `begin` is a value the real method really refuses.
        let fitting = super::viewport::Viewport::compute(
            1280,
            800,
            1280,
            COLS,
            ROWS,
            GridMargins { x: 0, y: 0 },
            2,
        )
        .expect("the 1280x800 layout");
        let overflowing = super::viewport::Viewport {
            pix_w: usize::MAX,
            pix_h: 2,
            ..fitting
        };
        assert_eq!(
            overflowing.required_buffer_words(),
            Err(ViewportError::ArithmeticOverflow)
        );

        fresh();
        machine(|m| {
            m.desc = Some(descriptor(1280, 800));
            m.overflow_words = true;
        });
        begin();
        assert_off();
        assert!(cons().off.is_none());
        assert!(machine(|m| m.presents.is_empty()));
        assert!(machine(|m| m.lines.is_empty()));

        let running = started(1280, 800, PixelFormat::Bgr, 2, (0, 208));
        machine(|m| m.overflow_words = true);
        begin();
        assert_off();
        assert_nothing_moved(&running, Vec::new());
    }

    #[test]
    fn a_screen_the_console_fits_starts_it_once() {
        // The 1280x800 desktop screen: scale 2, 1280x384 pixels.
        let running = started(1280, 800, PixelFormat::Bgr, 2, (0, 208));
        assert_eq!(running.words, 1280 * 384);

        // The 640-wide edge the refusal above sits on: scale 1, 640x192.
        let running = started(640, 480, PixelFormat::Bgr, 1, (0, 144));
        assert_eq!(running.words, 640 * 192);

        // The other 32-bit format the handoff can store: the console starts it
        // the same way and names it.
        let running = started(1280, 800, PixelFormat::Rgb, 2, (0, 208));
        assert_eq!(running.words, 1280 * 384);
    }
}
