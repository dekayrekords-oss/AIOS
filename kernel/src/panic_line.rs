//! The kernel panic line, rendered without `core::fmt` (Stage E6a-2).
//!
//! The panic handler writes this one line to the serial console, to the
//! firmware console (before exit) and to the fatal screen. Nothing here
//! formats: the location is written with a fixed decimal writer, and the
//! message only when it is a plain string. A message with arguments (an
//! `assert_eq!` with its values, an index out of bounds with its numbers, an
//! `expect` on a `Result` with its error) is not rendered; `[fmt_elided]`
//! stands in its place. So no formatting dispatch, and no panic raised inside
//! one, is reachable from the handler. Pure: no `crate::` paths, no `unsafe`,
//! no indexing that can panic; host tests include this file directly.
//!
//! Stage E6a-2 r3: the same line writer, at a smaller capacity, builds the
//! serial refusal notice and the `[LOCK:*]` diagnostics, so the lock and
//! serial paths format nothing either (they closed the formatting cycle the
//! panic-path bound charged six times).

/// Bytes of the line: the fatal screen's message limit (512) plus one, so the
/// screen still marks a line that did not fit.
pub const PANIC_LINE_BYTES: usize = 513;

/// Stands in for a message that has arguments.
pub const FMT_ELIDED: &[u8] = b"[fmt_elided]";

/// Ends a line that did not fit: it overwrites the last bytes of the full
/// line, which stays `PANIC_LINE_BYTES` long, so the screen marks it too.
pub const TRUNCATED: &[u8] = b" [truncated]";

/// A fixed line of `N` bytes that stops at its capacity and remembers that
/// it was cut.
pub struct PanicLine<const N: usize = PANIC_LINE_BYTES> {
    buf: [u8; N],
    len: usize,
    cut: bool,
}

impl<const N: usize> PanicLine<N> {
    pub const fn new() -> Self {
        Self { buf: [0; N], len: 0, cut: false }
    }

    pub fn push(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            let Some(slot) = self.buf.get_mut(self.len) else {
                self.cut = true;
                return;
            };
            *slot = byte;
            self.len += 1;
        }
    }

    pub fn push_decimal(&mut self, value: u64) {
        let mut digits = [0u8; 20];
        let mut used = 0;
        let mut rest = value;
        for slot in digits.iter_mut().rev() {
            *slot = b'0' + (rest % 10) as u8;
            rest /= 10;
            used += 1;
            if rest == 0 {
                break;
            }
        }
        self.push(digits.get(digits.len() - used..).unwrap_or(&[]));
    }

    /// Two lowercase hex digits.
    pub fn push_hex2(&mut self, value: u8) {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let high = HEX.get(usize::from(value >> 4)).copied().unwrap_or(b'?');
        let low = HEX.get(usize::from(value & 0xf)).copied().unwrap_or(b'?');
        self.push(&[high, low]);
    }

    /// Mark a cut line: its last bytes become `TRUNCATED`.
    pub fn seal(&mut self) {
        if !self.cut {
            return;
        }
        let from = self.len.saturating_sub(TRUNCATED.len());
        for (slot, &byte) in self.buf.iter_mut().skip(from).zip(TRUNCATED) {
            *slot = byte;
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        self.buf.get(..self.len).unwrap_or(&[])
    }
}

/// `!! KERNEL PANIC: panicked at <file>:<line>:<column>:` and, on the next
/// line, the message if it is a plain string, else `[fmt_elided]`. No trailing
/// newline. Without a location: `!! KERNEL PANIC: panicked:`. A line longer
/// than `PANIC_LINE_BYTES` ends in `TRUNCATED`.
pub fn render(line: &mut PanicLine, location: Option<(&str, u32, u32)>, message: Option<&str>) {
    line.push(b"!! KERNEL PANIC: panicked");
    if let Some((file, at_line, at_column)) = location {
        line.push(b" at ");
        line.push(file.as_bytes());
        line.push(b":");
        line.push_decimal(u64::from(at_line));
        line.push(b":");
        line.push_decimal(u64::from(at_column));
    }
    line.push(b":\n");
    line.push(message.map_or(FMT_ELIDED, str::as_bytes));
    line.seal();
}
