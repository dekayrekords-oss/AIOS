//! Unified keyboard/pointer events for the desktop consumer.

use crate::{Action, KeyEvent, MouseButton};

/// One input event, before it is translated into shell bytes or WM calls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputEvent {
    Key(KeyEvent),
    PointerMove { dx: i32, dy: i32 },
    Button { button: MouseButton, pressed: bool },
}

impl InputEvent {
    /// Releases are retained under pressure because losing one leaves a key or
    /// button logically held down. This is the keyboard queue's existing rule,
    /// extended to pointer buttons.
    fn is_release(&self) -> bool {
        match self {
            InputEvent::Key(ev) => ev.action == Action::Release,
            InputEvent::Button { pressed, .. } => !pressed,
            InputEvent::PointerMove { .. } => false,
        }
    }
}

/// Sixty-four events: a short typing/motion burst, not an unbounded log.
pub const INPUT_QUEUE_CAPACITY: usize = 64;

/// Fixed, allocation-free queue shared by keyboard and mouse producers.
///
/// On overflow it drops the oldest non-release, preserving order among the
/// events that remain. If every event is a release it drops the oldest release.
#[derive(Clone, Debug)]
pub struct InputQueue {
    buf: [Option<InputEvent>; INPUT_QUEUE_CAPACITY],
    head: usize,
    len: usize,
    dropped: u32,
}

impl InputQueue {
    pub const fn new() -> Self {
        Self {
            buf: [None; INPUT_QUEUE_CAPACITY],
            head: 0,
            len: 0,
            dropped: 0,
        }
    }

    pub fn push(&mut self, event: InputEvent) {
        if self.len == INPUT_QUEUE_CAPACITY {
            self.drop_one();
        }
        let idx = (self.head + self.len) % INPUT_QUEUE_CAPACITY;
        self.buf[idx] = Some(event);
        self.len += 1;
    }

    fn drop_one(&mut self) {
        let mut drop_at = 0usize;
        for i in 0..self.len {
            let idx = (self.head + i) % INPUT_QUEUE_CAPACITY;
            if self.buf[idx].as_ref().is_some_and(|ev| !ev.is_release()) {
                drop_at = i;
                break;
            }
        }
        if drop_at == 0 {
            self.buf[self.head] = None;
            self.head = (self.head + 1) % INPUT_QUEUE_CAPACITY;
            self.len -= 1;
        } else {
            for i in drop_at..self.len - 1 {
                let dst = (self.head + i) % INPUT_QUEUE_CAPACITY;
                let src = (self.head + i + 1) % INPUT_QUEUE_CAPACITY;
                self.buf[dst] = self.buf[src];
            }
            let last = (self.head + self.len - 1) % INPUT_QUEUE_CAPACITY;
            self.buf[last] = None;
            self.len -= 1;
        }
        self.dropped = self.dropped.saturating_add(1);
    }

    pub fn pop(&mut self) -> Option<InputEvent> {
        if self.len == 0 {
            return None;
        }
        let event = self.buf[self.head].take();
        self.head = (self.head + 1) % INPUT_QUEUE_CAPACITY;
        self.len -= 1;
        event
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn dropped(&self) -> u32 {
        self.dropped
    }

    pub fn clear(&mut self) {
        while self.pop().is_some() {}
        self.dropped = 0;
    }
}

impl Default for InputQueue {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Key, Modifiers};

    fn key(action: Action) -> InputEvent {
        InputEvent::Key(KeyEvent {
            key: Key::A,
            action,
            mods: Modifiers::default(),
            extended: false,
            make: 0x1e,
        })
    }

    fn motion() -> InputEvent {
        InputEvent::PointerMove { dx: 1, dy: -1 }
    }

    #[test]
    fn preserves_mixed_event_order() {
        let mut q = InputQueue::new();
        let events = [
            key(Action::Press),
            motion(),
            InputEvent::Button {
                button: MouseButton::Left,
                pressed: true,
            },
            key(Action::Release),
        ];
        for event in events {
            q.push(event);
        }
        assert_eq!(q.len(), events.len());
        for expected in events {
            assert_eq!(q.pop(), Some(expected));
        }
        assert!(q.is_empty());
    }

    #[test]
    fn overflow_retains_key_and_button_releases() {
        let mut q = InputQueue::new();
        q.push(key(Action::Release));
        q.push(InputEvent::Button {
            button: MouseButton::Right,
            pressed: false,
        });
        for _ in 0..INPUT_QUEUE_CAPACITY - 2 {
            q.push(motion());
        }
        q.push(motion());
        assert_eq!(q.dropped(), 1);
        assert_eq!(q.len(), INPUT_QUEUE_CAPACITY);
        assert_eq!(q.pop(), Some(key(Action::Release)));
        assert_eq!(
            q.pop(),
            Some(InputEvent::Button {
                button: MouseButton::Right,
                pressed: false,
            })
        );
    }

    #[test]
    fn clear_empties_the_queue_and_its_drop_count() {
        let mut q = InputQueue::new();
        for _ in 0..=INPUT_QUEUE_CAPACITY {
            q.push(motion());
        }
        assert_eq!(q.dropped(), 1);
        q.clear();
        assert!(q.is_empty());
        assert_eq!(q.dropped(), 0);
    }
}
