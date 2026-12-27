//! An ASCII input caret and a four-entry recall ring. Existing chat strings
//! are reserved for LIMIT bytes before the window is published.
use alloc::string::String;
const LIMIT: usize = 192;
const HISTORY: usize = 4;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Edit {
    Left,
    Right,
    Home,
    End,
    Delete,
    Backspace,
    Clear,
    Older,
    Newer,
    Insert(u8),
}
#[derive(Clone, Copy)]
struct Saved {
    buf: [u8; LIMIT],
    len: usize,
}
impl Saved {
    const EMPTY: Self = Self {
        buf: [0; LIMIT],
        len: 0,
    };
    fn store(&mut self, line: &str) {
        // Callers have verified both size and printable ASCII.
        self.buf[..line.len()].copy_from_slice(line.as_bytes());
        self.len = line.len();
    }
    fn text(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}
pub(super) struct Composer {
    caret: usize,
    draft: Saved,
    saved_pos: usize,
    history: [Saved; HISTORY],
    count: usize,
    nav: Option<usize>,
}
fn valid(line: &str) -> bool {
    line.len() <= LIMIT && line.bytes().all(|b| (32..=126).contains(&b))
}
impl Composer {
    pub(super) const fn new() -> Self {
        Self {
            caret: 0,
            draft: Saved::EMPTY,
            saved_pos: 0,
            history: [Saved::EMPTY; HISTORY],
            count: 0,
            nav: None,
        }
    }
    pub(super) fn cursor(&self) -> usize {
        self.caret
    }
    pub(super) fn edit(&mut self, line: &mut String, op: Edit) -> bool {
        if !valid(line) || self.caret > line.len() {
            return false;
        }
        let prev = self.caret;
        match op {
            Edit::Left => self.caret = prev.saturating_sub(1),
            Edit::Right => self.caret = (prev + 1).min(line.len()),
            Edit::Home => self.caret = 0,
            Edit::End => self.caret = line.len(),
            Edit::Clear => {
                if line.is_empty() {
                    return false;
                }
                line.clear();
                self.caret = 0;
                self.nav = None;
                return true;
            }
            Edit::Delete | Edit::Backspace => {
                if op == Edit::Backspace {
                    if prev == 0 {
                        return false;
                    }
                    self.caret -= 1;
                }
                if self.caret == line.len() {
                    return false;
                }
                line.remove(self.caret);
                self.nav = None;
                return true;
            }
            Edit::Insert(b) => {
                if !(32..=126).contains(&b) || line.len() >= LIMIT || line.try_reserve(1).is_err() {
                    return false;
                }
                line.insert(prev, char::from(b));
                self.caret += 1;
                self.nav = None;
            }
            Edit::Older | Edit::Newer => return self.recall(line, op == Edit::Older),
        }
        self.caret != prev
    }
    pub(super) fn submitted(&mut self, prompt: &str) {
        if valid(prompt) && !prompt.trim().is_empty() {
            let existing = self.history[..self.count]
                .iter()
                .position(|entry| entry.text() == prompt);
            let end = existing.unwrap_or(self.count.min(HISTORY - 1));
            self.history[..=end].rotate_right(1);
            self.history[0].store(prompt);
            if existing.is_none() {
                self.count = (self.count + 1).min(HISTORY);
            }
        }
        self.draft = Saved::EMPTY;
        self.saved_pos = 0;
        self.caret = 0;
        self.nav = None;
    }
    fn recall(&mut self, line: &mut String, older: bool) -> bool {
        let next = match (self.nav, older) {
            (None, true) if self.count > 0 => Some(0),
            (Some(k), true) if k + 1 < self.count => Some(k + 1),
            (Some(k), false) => k.checked_sub(1),
            _ => return false,
        };
        let scratch = next.map(|n| self.history[n]).unwrap_or(self.draft);
        let value = scratch.text();
        let pos = if next.is_some() {
            value.len()
        } else {
            self.saved_pos
        };
        if line
            .try_reserve(value.len().saturating_sub(line.len()))
            .is_err()
        {
            return false;
        }
        if self.nav.is_none() {
            self.draft.store(line);
            self.saved_pos = self.caret;
        }
        let changed = line.as_str() != value || self.caret != pos;
        line.clear();
        line.push_str(value);
        self.caret = pos;
        self.nav = next;
        changed
    }
    pub(super) fn viewport(&self, line: &str, available: usize) -> (usize, usize) {
        let pos = self.caret.min(line.len());
        if available == 0 {
            return (pos, 0);
        }
        let start = pos.saturating_add(1).saturating_sub(available);
        (start, pos - start)
    }
}
