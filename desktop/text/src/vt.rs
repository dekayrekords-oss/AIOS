//! A VT-100 subset parser, as a pure byte-driven state machine.
//!
//! ## Why this is here and not in the kernel
//!
//! The kernel scaffold's parser could not be tested: the kernel is a `[[bin]]`
//! with no host harness, so nothing exercised it. When it was finally read
//! closely it turned out to be wrong in a way no boot log would have shown —
//! it called `process_escape` on the *first* byte after `ESC` and reset its
//! state there, so `ESC [ 2 J` consumed `ESC` and `[`, then printed `2` and `J`
//! as ordinary characters. Every escape sequence degraded to visible garbage
//! and no sequence was ever applied.
//!
//! A parser is pure logic: bytes in, a decision out. It has no device
//! dependency, no allocation, and no reason to live in the kernel. Here it is
//! host-tested, and `kernel/src/desktop/terminal.rs` keeps only what is
//! genuinely platform-side — the grid, the global, and the mapping from a
//! caller's buffer to a surface.
//!
//! ## The split of responsibility
//!
//! The parser knows the **standard**: which bytes form a sequence, how absent
//! or zero parameters default, and that `CSI H` addresses a 1-based screen.
//! The caller knows the **screen**: its size, so clamping to the last row and
//! column stays with the caller. So [`Csi::CursorPosition`] reports 0-based,
//! already-defaulted, **unclamped** coordinates.
//!
//! ## Allocation
//!
//! None. The parameter buffer is a fixed array in the parser, and a sequence
//! that overruns it is abandoned rather than growing. That matters because this
//! runs in early boot, before a heap is necessarily available, and because
//! allocating per escape sequence is a per-keystroke cost on an input path.

/// Bytes of parameter string the parser will accumulate before abandoning a
/// sequence. The kernel scaffold used 32; nothing in the supported subset
/// needs more than a few.
pub const MAX_SEQ: usize = 32;

/// The number of numeric parameters a sequence may carry.
pub const MAX_PARAMS: usize = 8;

/// A control character the terminal model owns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    /// `LF` (0x0A)
    LineFeed,
    /// `CR` (0x0D)
    CarriageReturn,
    /// `HT` (0x09)
    Tab,
    /// `BS` (0x08)
    Backspace,
}

/// What `CSI J` (display) and `CSI K` (line) should erase.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EraseMode {
    /// `0`: from the cursor to the end.
    ToEnd,
    /// `2`: everything.
    All,
    /// Anything else in the subset we do not implement. Carried rather than
    /// dropped so a caller can decide, and so a test can tell "unimplemented"
    /// from "not a sequence".
    Unsupported(usize),
}

/// A parsed SGR parameter list, e.g. `1;31` from `CSI 1;31 m`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sgr {
    nums: [usize; MAX_PARAMS],
    len: usize,
}

impl Sgr {
    /// The parameters, in order.
    pub fn params(&self) -> &[usize] {
        &self.nums[..self.len]
    }

    /// The parameter at `i`, or `None`.
    pub fn get(&self, i: usize) -> Option<usize> {
        self.nums.get(i).copied().filter(|_| i < self.len)
    }

    /// `true` when the sequence carried no parameters (`CSI m`, meaning reset).
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// A parsed CSI sequence from the supported subset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Csi {
    /// `CSI H` / `CSI f`: 0-based, already defaulted to `(0, 0)`, **not**
    /// clamped to the screen.
    CursorPosition { row: usize, col: usize },
    /// `CSI n A`: move up `n`, at least 1.
    CursorUp(usize),
    /// `CSI n B`: move down `n`, at least 1.
    CursorDown(usize),
    /// `CSI n C`: move forward `n`, at least 1.
    CursorForward(usize),
    /// `CSI n D`: move back `n`, at least 1.
    CursorBack(usize),
    /// `CSI n J`: erase the display.
    EraseDisplay(EraseMode),
    /// `CSI n K`: erase the line.
    EraseLine(EraseMode),
    /// `CSI ... m`: select graphic rendition.
    Sgr(Sgr),
}

/// What one input byte means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// Store this byte in a cell, verbatim.
    Print(u8),
    /// Apply a control character.
    Control(Control),
    /// Apply a parsed sequence.
    Csi(Csi),
    /// Do nothing: either part of a sequence still being accumulated, or a
    /// sequence outside the supported subset.
    Ignore,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Ordinary characters.
    Ground,
    /// `ESC` seen, waiting for the byte that says what kind of sequence.
    Escape,
    /// `ESC [`, accumulating parameters until a final byte.
    Csi,
}

/// A byte-fed VT-100 subset parser.
///
/// `feed` returns exactly one [`Event`] per byte, so a caller can drive it from
/// any input source — a serial byte, a keyboard event, a slice — without the
/// parser knowing or caring which.
#[derive(Clone, Copy, Debug)]
pub struct Parser {
    state: State,
    buf: [u8; MAX_SEQ],
    len: usize,
}

impl Default for Parser {
    fn default() -> Self {
        Self::new()
    }
}

impl Parser {
    /// A parser at the start of the ground state.
    pub const fn new() -> Self {
        Self {
            state: State::Ground,
            buf: [0u8; MAX_SEQ],
            len: 0,
        }
    }

    /// `true` when the parser is part-way through a sequence.
    pub const fn in_sequence(&self) -> bool {
        !matches!(self.state, State::Ground)
    }

    /// Feed one byte, and get the one thing to do about it.
    pub fn feed(&mut self, byte: u8) -> Event {
        match self.state {
            State::Ground => self.ground(byte),
            State::Escape => self.escape(byte),
            State::Csi => self.csi(byte),
        }
    }

    fn ground(&mut self, byte: u8) -> Event {
        match byte {
            0x1B => {
                self.state = State::Escape;
                self.len = 0;
                Event::Ignore
            }
            0x0A => Event::Control(Control::LineFeed),
            0x0D => Event::Control(Control::CarriageReturn),
            0x09 => Event::Control(Control::Tab),
            0x08 => Event::Control(Control::Backspace),
            _ => Event::Print(byte),
        }
    }

    fn escape(&mut self, byte: u8) -> Event {
        match byte {
            b'[' => {
                self.state = State::Csi;
                self.len = 0;
                Event::Ignore
            }
            // A second ESC restarts; anything else is a two-byte escape this
            // subset does not implement (e.g. `ESC c`), so it is dropped whole.
            0x1B => {
                self.len = 0;
                Event::Ignore
            }
            _ => {
                self.state = State::Ground;
                Event::Ignore
            }
        }
    }

    fn csi(&mut self, byte: u8) -> Event {
        // 0x40..=0x7E is a final byte: the sequence is complete.
        if (0x40..=0x7E).contains(&byte) {
            let params = self.len;
            let event = parse_csi(&self.buf[..params], byte);
            self.state = State::Ground;
            self.len = 0;
            return match event {
                Some(csi) => Event::Csi(csi),
                None => Event::Ignore,
            };
        }

        // Still accumulating. An overlong sequence is abandoned rather than
        // truncated, so a malformed stream cannot be half-applied.
        if self.len >= MAX_SEQ {
            self.state = State::Ground;
            self.len = 0;
            return Event::Ignore;
        }
        self.buf[self.len] = byte;
        self.len += 1;
        Event::Ignore
    }
}

/// Interpret an accumulated parameter string and a final byte.
///
/// Returns `None` for a final byte outside the supported subset, so an
/// unimplemented sequence is ignored rather than guessed at.
fn parse_csi(params: &[u8], final_byte: u8) -> Option<Csi> {
    let mut nums = [0usize; MAX_PARAMS];
    // `last` is the index of the parameter currently being accumulated, so the
    // number of parameters is `last + 1` once any parameter byte has been seen.
    let mut last = 0usize;
    let mut any = false;

    for &b in params {
        match b {
            b';' => {
                last += 1;
                if last >= MAX_PARAMS {
                    return None;
                }
                any = true;
            }
            b'0'..=b'9' => {
                nums[last] = nums[last]
                    .saturating_mul(10)
                    .saturating_add((b - b'0') as usize);
                any = true;
            }
            // An intermediate byte (0x20..=0x2F) belongs to a sequence we do
            // not implement.
            _ => return None,
        }
    }

    let count = if any { last + 1 } else { 0 };
    let n = |i: usize| nums.get(i).copied().unwrap_or(0);

    Some(match final_byte {
        // 1-based addressing; absent or 0 means 1, which is index 0.
        b'H' | b'f' => Csi::CursorPosition {
            row: n(0).saturating_sub(1),
            col: n(1).saturating_sub(1),
        },
        b'A' => Csi::CursorUp(n(0).max(1)),
        b'B' => Csi::CursorDown(n(0).max(1)),
        b'C' => Csi::CursorForward(n(0).max(1)),
        b'D' => Csi::CursorBack(n(0).max(1)),
        b'J' => Csi::EraseDisplay(match n(0) {
            0 => EraseMode::ToEnd,
            2 => EraseMode::All,
            other => EraseMode::Unsupported(other),
        }),
        b'K' => Csi::EraseLine(match n(0) {
            0 => EraseMode::ToEnd,
            2 => EraseMode::All,
            other => EraseMode::Unsupported(other),
        }),
        b'm' => {
            // `CSI m` with an empty parameter string is SGR reset, i.e. the
            // same as `CSI 0 m` -- the one case where "no parameters" means
            // "one parameter, zero". A caller that skipped an empty list would
            // silently lose every reset.
            if count == 0 {
                nums[0] = 0;
                Csi::Sgr(Sgr { nums, len: 1 })
            } else {
                Csi::Sgr(Sgr {
                    nums,
                    len: count.min(MAX_PARAMS),
                })
            }
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feed every byte of `bytes` and collect the events.
    fn events(bytes: &[u8]) -> Vec<Event> {
        let mut p = Parser::new();
        bytes.iter().map(|&b| p.feed(b)).collect()
    }

    /// Feed every byte and collect only the `Csi` events.
    fn csis(bytes: &[u8]) -> Vec<Csi> {
        events(bytes)
            .into_iter()
            .filter_map(|e| match e {
                Event::Csi(c) => Some(c),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn ordinary_bytes_are_printed_verbatim() {
        assert_eq!(
            events(b"Hi!"),
            vec![Event::Print(b'H'), Event::Print(b'i'), Event::Print(b'!')]
        );
    }

    #[test]
    fn control_characters_are_recognised_and_not_printed() {
        assert_eq!(
            events(b"\n\r\t\x08"),
            vec![
                Event::Control(Control::LineFeed),
                Event::Control(Control::CarriageReturn),
                Event::Control(Control::Tab),
                Event::Control(Control::Backspace),
            ]
        );
    }

    #[test]
    fn a_clear_screen_sequence_yields_exactly_one_event() {
        // The regression that motivated extracting this. The scaffold's parser
        // ran on the first byte after ESC and reset there, so `ESC [ 2 J`
        // produced Print('2') and Print('J') and no sequence at all: escape
        // sequences were printed as text. Exactly one Csi, and nothing printed.
        let ev = events(b"\x1b[2J");
        assert_eq!(
            ev,
            vec![
                Event::Ignore,
                Event::Ignore,
                Event::Ignore,
                Event::Csi(Csi::EraseDisplay(EraseMode::All))
            ]
        );
        assert!(
            !ev.iter().any(|e| matches!(e, Event::Print(_))),
            "no byte of the sequence may be printed"
        );
    }

    #[test]
    fn the_parser_does_not_fire_early_on_a_longer_sequence() {
        // The same defect, but where the first byte after `[` is a digit: the
        // scaffold would have printed '1', ';', '3', '1', 'm'.
        let ev = events(b"\x1b[1;31m");
        assert_eq!(ev.iter().filter(|e| matches!(e, Event::Csi(_))).count(), 1);
        assert!(!ev.iter().any(|e| matches!(e, Event::Print(_))));
    }

    #[test]
    fn cursor_position_is_one_based_defaulted_and_unclamped() {
        assert_eq!(
            csis(b"\x1b[5;10H"),
            vec![Csi::CursorPosition { row: 4, col: 9 }]
        );
        // No parameters at all: row 1, column 1 -> index 0, 0.
        assert_eq!(
            csis(b"\x1b[H"),
            vec![Csi::CursorPosition { row: 0, col: 0 }]
        );
        // An explicit 0 means 1, per the standard.
        assert_eq!(
            csis(b"\x1b[0;0H"),
            vec![Csi::CursorPosition { row: 0, col: 0 }]
        );
        // `f` is the same as `H`.
        assert_eq!(
            csis(b"\x1b[3;4f"),
            vec![Csi::CursorPosition { row: 2, col: 3 }]
        );
        // Unclamped: the parser does not know the screen size. A 200-row
        // request comes through as 199, for the caller to clamp.
        assert_eq!(
            csis(b"\x1b[200;200H"),
            vec![Csi::CursorPosition { row: 199, col: 199 }]
        );
    }

    #[test]
    fn cursor_movement_defaults_to_one() {
        assert_eq!(csis(b"\x1b[A"), vec![Csi::CursorUp(1)]);
        assert_eq!(csis(b"\x1b[B"), vec![Csi::CursorDown(1)]);
        assert_eq!(csis(b"\x1b[C"), vec![Csi::CursorForward(1)]);
        assert_eq!(csis(b"\x1b[D"), vec![Csi::CursorBack(1)]);
        assert_eq!(csis(b"\x1b[7A"), vec![Csi::CursorUp(7)]);
        assert_eq!(csis(b"\x1b[0B"), vec![Csi::CursorDown(1)]);
    }

    #[test]
    fn erase_modes_are_distinguished_from_unimplemented_ones() {
        assert_eq!(csis(b"\x1b[J"), vec![Csi::EraseDisplay(EraseMode::ToEnd)]);
        assert_eq!(csis(b"\x1b[0J"), vec![Csi::EraseDisplay(EraseMode::ToEnd)]);
        assert_eq!(csis(b"\x1b[2J"), vec![Csi::EraseDisplay(EraseMode::All)]);
        assert_eq!(csis(b"\x1b[K"), vec![Csi::EraseLine(EraseMode::ToEnd)]);
        assert_eq!(csis(b"\x1b[2K"), vec![Csi::EraseLine(EraseMode::All)]);
        // 1 is "to the start", which this subset does not implement. It must
        // not be silently treated as 0 or 2.
        assert_eq!(
            csis(b"\x1b[1J"),
            vec![Csi::EraseDisplay(EraseMode::Unsupported(1))]
        );
    }

    #[test]
    fn sgr_parameters_are_reported_in_order() {
        let c = csis(b"\x1b[1;31;44m");
        assert_eq!(c.len(), 1);
        match c[0] {
            Csi::Sgr(s) => {
                assert_eq!(s.params(), &[1, 31, 44]);
                assert_eq!(s.get(0), Some(1));
                assert_eq!(s.get(2), Some(44));
                assert_eq!(s.get(3), None);
                assert!(!s.is_empty());
            }
            other => panic!("expected Sgr, got {other:?}"),
        }
    }

    #[test]
    fn a_bare_sgr_is_a_reset() {
        // `CSI m` is "reset to defaults", i.e. the same as `CSI 0 m`. It must
        // not be an empty parameter list that a caller skips.
        match csis(b"\x1b[m")[0] {
            Csi::Sgr(s) => {
                assert_eq!(s.params(), &[0]);
                assert!(!s.is_empty());
            }
            other => panic!("expected Sgr, got {other:?}"),
        }
        assert_eq!(csis(b"\x1b[0m")[0], csis(b"\x1b[m")[0]);
    }

    #[test]
    fn an_unimplemented_final_byte_is_ignored_not_printed() {
        // `CSI n` (device status report) is not in the subset. The whole
        // sequence is dropped; it must not leak its digits as text.
        let ev = events(b"\x1b[6n");
        assert!(
            !ev.iter().any(|e| matches!(e, Event::Print(_))),
            "no part of an unimplemented sequence may be printed"
        );
        assert!(!ev.iter().any(|e| matches!(e, Event::Csi(_))));
    }

    #[test]
    fn an_unimplemented_two_byte_escape_is_dropped_whole() {
        // `ESC c` (reset) is not implemented. Both bytes vanish.
        let ev = events(b"\x1bc");
        assert_eq!(ev, vec![Event::Ignore, Event::Ignore]);
    }

    #[test]
    fn text_after_a_sequence_is_printed_again() {
        // The parser must return to ground, not stay stuck mid-sequence.
        let ev = events(b"\x1b[2Jok");
        assert_eq!(
            ev,
            vec![
                Event::Ignore,
                Event::Ignore,
                Event::Ignore,
                Event::Csi(Csi::EraseDisplay(EraseMode::All)),
                Event::Print(b'o'),
                Event::Print(b'k'),
            ]
        );
    }

    #[test]
    fn an_overlong_sequence_is_abandoned_rather_than_truncated() {
        // More parameters than MAX_SEQ bytes: the whole sequence is dropped, and
        // the parser recovers so later text still prints.
        let mut bytes = vec![0x1B, b'['];
        bytes.extend(std::iter::repeat_n(b'1', MAX_SEQ + 4));
        bytes.push(b'm');
        bytes.extend_from_slice(b"Z");
        let ev = events(&bytes);
        assert!(
            !ev.iter().any(|e| matches!(e, Event::Csi(_))),
            "the overlong sequence must not be applied"
        );
        assert_eq!(ev.last(), Some(&Event::Print(b'Z')));
    }

    #[test]
    fn a_sequence_split_across_feeds_is_assembled() {
        // The parser is a state machine, not a slice matcher: feeding one byte
        // at a time must give the same result as feeding the whole slice.
        let mut p = Parser::new();
        let mut out = Vec::new();
        for b in b"\x1b[1;31mX" {
            out.push(p.feed(*b));
        }
        assert_eq!(
            out,
            vec![
                Event::Ignore, // ESC
                Event::Ignore, // [
                Event::Ignore, // 1
                Event::Ignore, // ;
                Event::Ignore, // 3
                Event::Ignore, // 1
                Event::Csi(Csi::Sgr(Sgr {
                    nums: [1, 31, 0, 0, 0, 0, 0, 0],
                    len: 2
                })),
                Event::Print(b'X'),
            ]
        );
    }

    #[test]
    fn in_sequence_tracks_the_state_honestly() {
        let mut p = Parser::new();
        assert!(!p.in_sequence());
        assert_eq!(p.feed(0x1B), Event::Ignore);
        assert!(p.in_sequence());
        assert_eq!(p.feed(b'['), Event::Ignore);
        assert!(p.in_sequence());
        assert!(matches!(p.feed(b'2'), Event::Ignore));
        assert!(p.in_sequence());
        assert!(matches!(p.feed(b'J'), Event::Csi(_)));
        assert!(!p.in_sequence(), "the sequence is complete");
    }

    #[test]
    fn a_high_byte_in_the_ground_state_is_printed_not_dropped() {
        // The kernel stores a byte per cell; a byte >= 0x80 is still content,
        // and the renderer draws it as the fallback box. The parser must pass
        // it through rather than discard it.
        assert_eq!(
            events(&[0x80, 0xFF]),
            vec![Event::Print(0x80), Event::Print(0xFF)]
        );
    }
}
