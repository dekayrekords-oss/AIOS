//! DESKTOP-8 — the launcher: what the top bar's menu offers, and what a key
//! does to it.
//!
//! Pure by construction: no device, no `crate::` item, no allocation. The
//! session owns the menu's window and the windows the entries toggle; this
//! module owns the model (which entries exist, which key picks one, what the
//! menu says about a window that is open) and draws it into a surface the
//! caller owns, so all of it is host-testable through `#[path]` in `xtask`.
//!
//! ## The key
//!
//! The keyboard driver produces ASCII text, Enter, Backspace and Tab, and
//! nothing else: Ctrl and Alt suppress text, and the arrows and function keys
//! produce no byte at all. Tab is therefore the only key a menu can open on
//! without stealing a character the shell would have typed, so Tab opens the
//! menu and Tab or Enter closes it. While the menu is open every other byte
//! is swallowed, so a stray key cannot reach the shell behind it.
//!
//! ## What is installed
//!
//! The terminal and the assistant have windows in the tree, so their entries
//! toggle a real window. Files (DESKTOP-9) and Monitor (DESKTOP-10) do not
//! exist yet: their entries are listed, say so, and leave the menu open
//! rather than pretending to open something.
//!
//! Closing the assistant takes its transport down with it, and reopening the
//! window does not bring the transport back — that belongs to the assistant's
//! own card, not to the menu.

use aios_text_render::Surface;

use super::look::{self, Look};

/// The window's title. A panel draws no title bar, so this is only what a
/// caller sees in the window table.
pub const TITLE: &str = "Launcher";

/// The key that opens the menu, and closes it again.
pub const KEY: u8 = b'\t';

/// What a menu entry names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry {
    /// The window that hosts the shell.
    Terminal,
    /// The assistant's chat panel (DESKTOP-7).
    Assistant,
    /// The file browser (DESKTOP-9, not built yet).
    Files,
    /// The system monitor (DESKTOP-10, not built yet).
    Monitor,
}

/// Every entry, in the order the menu lists them.
pub const ENTRIES: [Entry; 4] = [
    Entry::Terminal,
    Entry::Assistant,
    Entry::Files,
    Entry::Monitor,
];

impl Entry {
    /// This entry's position in [`ENTRIES`].
    pub const fn index(self) -> usize {
        match self {
            Entry::Terminal => 0,
            Entry::Assistant => 1,
            Entry::Files => 2,
            Entry::Monitor => 3,
        }
    }

    /// The name the menu prints.
    pub const fn label(self) -> &'static str {
        match self {
            Entry::Terminal => "Terminal",
            Entry::Assistant => "Assistant",
            Entry::Files => "Files",
            Entry::Monitor => "Monitor",
        }
    }

    /// The digit that picks this entry while the menu is open.
    pub const fn digit(self) -> u8 {
        b'1' + self.index() as u8
    }

    /// The entry a digit picks, when it picks one.
    pub const fn from_digit(byte: u8) -> Option<Entry> {
        match byte {
            b'1' => Some(Entry::Terminal),
            b'2' => Some(Entry::Assistant),
            b'3' => Some(Entry::Files),
            b'4' => Some(Entry::Monitor),
            _ => None,
        }
    }

    /// Whether the window behind this entry exists in the tree today.
    pub const fn installed(self) -> bool {
        matches!(self, Entry::Terminal | Entry::Assistant)
    }
}

/// What the launcher wants done about a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// The byte is not the launcher's; it belongs to the shell.
    Pass,
    /// The byte was the launcher's and nothing else follows.
    Consumed,
    /// Toggle this entry's window. The menu has already closed itself.
    Toggle(Entry),
    /// This entry has no window yet: say so and leave the menu open.
    Missing(Entry),
}

/// The menu's state. Small on purpose: the windows are the session's, and the
/// only thing this owns is whether the menu is up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Launcher {
    open: bool,
}

impl Launcher {
    /// A closed menu.
    pub const fn new() -> Self {
        Launcher { open: false }
    }

    /// Whether the menu is up.
    pub const fn is_open(self) -> bool {
        self.open
    }

    /// Route one byte, before the shell's line editor sees it.
    ///
    /// A closed menu passes every byte except [`KEY`]. An open menu owns every
    /// byte: [`KEY`] and Enter close it, a digit picks an entry, and anything
    /// else is swallowed.
    pub fn key(&mut self, byte: u8) -> Action {
        if !self.open {
            if byte == KEY {
                self.open = true;
                return Action::Consumed;
            }
            return Action::Pass;
        }
        if byte == KEY || byte == b'\n' {
            self.open = false;
            return Action::Consumed;
        }
        match Entry::from_digit(byte) {
            Some(entry) if entry.installed() => {
                self.open = false;
                Action::Toggle(entry)
            }
            Some(entry) => Action::Missing(entry),
            None => Action::Consumed,
        }
    }
}

/// Poll `next` until a byte survives `route`, or the source is empty.
///
/// This is the launcher's counterpart of the shell's byte stream, and the one
/// rule it exists for: **a byte the launcher consumes must not read as an idle
/// keyboard.** The shell's line editor takes a serial byte when its keyboard
/// poll returns nothing, so a swallowed key that came back as `None` would let
/// one pending COM1 byte into the line for every key the menu ate. Draining
/// here means `None` means empty.
pub fn drain_consumed<N, R>(mut next: N, mut route: R) -> Option<u8>
where
    N: FnMut() -> Option<u8>,
    R: FnMut(u8) -> Option<u8>,
{
    loop {
        let byte = next()?;
        if let Some(passed) = route(byte) {
            return Some(passed);
        }
    }
}

/// Padding between the client edge and the text, in pixels, at scale 1.
pub const PAD: usize = 10;

/// The label column, in characters.
const LABEL_CHARS: usize = 10;

/// The longest word the state column prints.
const STATE_CHARS: usize = 13;

/// One row's height at scale 1: a glyph and the gap under it.
pub const ROW_H: usize = 12;

/// The narrowest client that takes every row at scale 1: the digit, the label
/// column, the state column and the padding.
pub const MENU_W: usize = PAD * 2 + (2 + LABEL_CHARS + 1 + STATE_CHARS) * look::GLYPH_PX;

/// The shortest client that takes every row at scale 1.
pub const MENU_H: usize = PAD * 2 + ENTRIES.len() * ROW_H;

/// The text scale a `w x h` client gets: 2 when every row fits at twice the
/// size, else 1.
pub const fn scale_for(w: usize, h: usize) -> usize {
    if w >= MENU_W * 2 && h >= MENU_H * 2 {
        2
    } else {
        1
    }
}

/// What the menu says about an entry.
pub const fn state_word(entry: Entry, open: bool) -> &'static str {
    if !entry.installed() {
        "not installed"
    } else if open {
        "open"
    } else {
        "closed"
    }
}

/// Draw the menu: one row per entry, its digit, its name and whether its
/// window is open.
pub fn paint(surface: &mut Surface<'_>, open: &[bool; 4], look: &Look) {
    let (w, h) = (surface.width(), surface.height());
    let format = surface.format();
    surface.fill_rect(0, 0, w, h, look.bar_bg.to_pixel(format));

    let scale = scale_for(w, h);
    let text_h = look::GLYPH_PX * scale;
    let row_h = ROW_H * scale;
    let pad = PAD * scale;
    for (row, entry) in ENTRIES.iter().enumerate() {
        let y = pad + row * row_h + (row_h.saturating_sub(text_h)) / 2;
        let digit = [entry.digit()];
        // A digit is ASCII, so this cannot fail; the fallback keeps the row
        // drawn rather than panicking on a byte this module itself produced.
        let digit = core::str::from_utf8(&digit).unwrap_or("?");
        look::draw_text(surface, pad, y, digit, look.bar_accent, scale);

        let label_x = pad + 2 * look::GLYPH_PX * scale;
        look::draw_text(surface, label_x, y, entry.label(), look.bar_fg, scale);

        let state_x = label_x + (LABEL_CHARS + 1) * look::GLYPH_PX * scale;
        let word = state_word(*entry, open[row]);
        let color = if !entry.installed() {
            look.bar_dim
        } else if open[row] {
            look.prompt_fg
        } else {
            look.bar_dim
        };
        look::draw_text(surface, state_x, y, word, color, scale);
    }
}
