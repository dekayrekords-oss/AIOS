//! Fixed event queue. No allocation. Never blocks.

use crate::key::{Action, KeyEvent};

/// Events retained for the console consumer.
///
/// Thirty-two is a line of typing plus modifiers, not a log. A slower consumer
/// loses an older non-release before it loses a key release, and the producer
/// never waits. A release is what clears Shift, Ctrl, and Alt. Dropping that
/// break and keeping the character repeats would leave the modifier stuck.
pub const QUEUE_CAPACITY: usize = 32;

/// Ring of [`KeyEvent`].
///
/// Overflow policy: drop the oldest event whose action is not
/// [`Action::Release`]. If every retained event is a release, drop the oldest.
/// Then store the new event. [`EventQueue::dropped`] saturates at `u32::MAX`.
/// [`EventQueue::clear`] also resets the drop counter.
#[derive(Clone, Debug)]
pub struct EventQueue {
    buf: [Option<KeyEvent>; QUEUE_CAPACITY],
    head: usize,
    len: usize,
    dropped: u32,
}

impl EventQueue {
    pub const fn new() -> Self {
        Self {
            buf: [None; QUEUE_CAPACITY],
            head: 0,
            len: 0,
            dropped: 0,
        }
    }

    pub fn push(&mut self, event: KeyEvent) {
        if self.len == QUEUE_CAPACITY {
            self.drop_one();
        }
        let idx = (self.head + self.len) % QUEUE_CAPACITY;
        self.buf[idx] = Some(event);
        self.len += 1;
    }

    /// Remove one event. Prefer the oldest Press or Repeat so a Release
    /// already in the queue survives character pressure. Order of the events
    /// that stay is unchanged.
    fn drop_one(&mut self) {
        let mut drop_at = 0usize;
        for i in 0..self.len {
            let idx = (self.head + i) % QUEUE_CAPACITY;
            let release = self.buf[idx]
                .as_ref()
                .is_some_and(|ev| ev.action == Action::Release);
            if !release {
                drop_at = i;
                break;
            }
        }
        if drop_at == 0 {
            self.buf[self.head] = None;
            self.head = (self.head + 1) % QUEUE_CAPACITY;
            self.len -= 1;
        } else {
            for i in drop_at..self.len - 1 {
                let dst = (self.head + i) % QUEUE_CAPACITY;
                let src = (self.head + i + 1) % QUEUE_CAPACITY;
                self.buf[dst] = self.buf[src];
            }
            let last = (self.head + self.len - 1) % QUEUE_CAPACITY;
            self.buf[last] = None;
            self.len -= 1;
        }
        self.dropped = self.dropped.saturating_add(1);
    }

    pub fn pop(&mut self) -> Option<KeyEvent> {
        if self.len == 0 {
            return None;
        }
        let event = self.buf[self.head].take();
        self.head = (self.head + 1) % QUEUE_CAPACITY;
        self.len -= 1;
        event
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Oldest events discarded because the queue was full.
    pub fn dropped(&self) -> u32 {
        self.dropped
    }

    pub fn clear(&mut self) {
        while self.pop().is_some() {}
        self.dropped = 0;
    }
}

impl Default for EventQueue {
    fn default() -> Self {
        Self::new()
    }
}
