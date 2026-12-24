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

    fn is_pointer_move(&self) -> bool {
        matches!(self, InputEvent::PointerMove { .. })
    }
}

/// Sixty-four events: a short typing/motion burst, not an unbounded log.
pub const INPUT_QUEUE_CAPACITY: usize = 64;

/// Fixed, allocation-free queue shared by keyboard and mouse producers.
///
/// Overflow drops events in three tiers while preserving order among the events
/// that remain:
/// 1. the oldest [`InputEvent::PointerMove`], if any is queued;
/// 2. if no pointer motion is queued, an incoming `PointerMove` is dropped so
///    mouse motion never evicts a discrete key or button event;
/// 3. otherwise the oldest non-release discrete event, or the oldest release if
///    every queued event is a release.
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
            if let Some(drop_at) = self.find_oldest(|ev| ev.is_pointer_move()) {
                self.remove_at(drop_at);
            } else if event.is_pointer_move() {
                // Never evict a discrete key or button event to admit a pointer
                // motion delta.
                self.dropped = self.dropped.saturating_add(1);
                return;
            } else {
                let drop_at = self.find_oldest(|ev| !ev.is_release()).unwrap_or(0);
                self.remove_at(drop_at);
            }
        }
        let idx = (self.head + self.len) % INPUT_QUEUE_CAPACITY;
        self.buf[idx] = Some(event);
        self.len += 1;
    }

    fn find_oldest(&self, pred: impl Fn(&InputEvent) -> bool) -> Option<usize> {
        for i in 0..self.len {
            let idx = (self.head + i) % INPUT_QUEUE_CAPACITY;
            if let Some(ev) = self.buf[idx].as_ref() {
                if pred(ev) {
                    return Some(i);
                }
            }
        }
        None
    }

    fn remove_at(&mut self, drop_at: usize) {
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

    fn key_named(key: Key, action: Action) -> InputEvent {
        InputEvent::Key(KeyEvent {
            key,
            action,
            mods: Modifiers::default(),
            extended: false,
            make: 0,
        })
    }

    #[test]
    fn pointer_motion_overflow_never_evicts_queued_keys_or_buttons() {
        let k1 = key_named(Key::H, Action::Press);
        let k2 = key_named(Key::I, Action::Press);
        let btn = InputEvent::Button {
            button: MouseButton::Left,
            pressed: true,
        };

        // 1. Wrapped ring with mixed discrete events and PointerMove overflow:
        //    only older PointerMove deltas are evicted; keys and buttons survive.
        let mut q = InputQueue::new();
        for _ in 0..20 {
            q.push(motion());
            assert_eq!(q.pop(), Some(motion()));
        }
        q.push(k1);
        q.push(k2);
        q.push(btn);
        for i in 0..INPUT_QUEUE_CAPACITY - 3 {
            q.push(InputEvent::PointerMove {
                dx: i as i32,
                dy: 0,
            });
        }
        assert_eq!(q.len(), INPUT_QUEUE_CAPACITY);
        assert_eq!(q.dropped(), 0);
        for i in 0..10 {
            q.push(InputEvent::PointerMove {
                dx: (100 + i) as i32,
                dy: 1,
            });
        }
        assert_eq!(q.dropped(), 10);
        assert_eq!(q.len(), INPUT_QUEUE_CAPACITY);
        assert_eq!(q.pop(), Some(k1));
        assert_eq!(q.pop(), Some(k2));
        assert_eq!(q.pop(), Some(btn));
        assert_eq!(q.pop(), Some(InputEvent::PointerMove { dx: 10, dy: 0 }));
        let mut rest = 0usize;
        let mut last = None;
        while let Some(ev) = q.pop() {
            rest += 1;
            last = Some(ev);
        }
        assert_eq!(rest, INPUT_QUEUE_CAPACITY - 4);
        assert_eq!(last, Some(InputEvent::PointerMove { dx: 109, dy: 1 }));

        // 2. Queue full of discrete keys (zero PointerMove queued): incoming
        //    PointerMove deltas are refused without evicting any key.
        let mut full_keys = InputQueue::new();
        for i in 0..INPUT_QUEUE_CAPACITY {
            let k = if i % 2 == 0 { Key::A } else { Key::B };
            full_keys.push(key_named(k, Action::Press));
        }
        for _ in 0..5 {
            full_keys.push(motion());
        }
        assert_eq!(full_keys.dropped(), 5);
        assert_eq!(full_keys.len(), INPUT_QUEUE_CAPACITY);
        for i in 0..INPUT_QUEUE_CAPACITY {
            let k = if i % 2 == 0 { Key::A } else { Key::B };
            assert_eq!(full_keys.pop(), Some(key_named(k, Action::Press)));
        }
        assert_eq!(full_keys.pop(), None);

        // 3. Incoming Key(Press) when queue holds [Key(Press), 63 x PointerMove]
        //    evicts the oldest PointerMove rather than the older Key(Press).
        let mut mixed = InputQueue::new();
        mixed.push(k1);
        for i in 0..INPUT_QUEUE_CAPACITY - 1 {
            mixed.push(InputEvent::PointerMove {
                dx: i as i32,
                dy: 0,
            });
        }
        mixed.push(k2);
        assert_eq!(mixed.dropped(), 1);
        assert_eq!(mixed.len(), INPUT_QUEUE_CAPACITY);
        assert_eq!(mixed.pop(), Some(k1));
        assert_eq!(mixed.pop(), Some(InputEvent::PointerMove { dx: 1, dy: 0 }));
        for _ in 0..INPUT_QUEUE_CAPACITY - 3 {
            assert!(mixed.pop().is_some());
        }
        assert_eq!(mixed.pop(), Some(k2));
        assert_eq!(mixed.pop(), None);

        // 4. Discrete-only overflow still retains key releases ahead of presses.
        let mut rel = InputQueue::new();
        let shift_rel = key_named(Key::LShift, Action::Release);
        rel.push(shift_rel);
        rel.push(k1);
        for _ in 2..INPUT_QUEUE_CAPACITY {
            rel.push(key(Action::Press));
        }
        rel.push(k2);
        assert_eq!(rel.dropped(), 1);
        assert_eq!(rel.pop(), Some(shift_rel));
        for _ in 0..INPUT_QUEUE_CAPACITY - 2 {
            assert_eq!(rel.pop(), Some(key(Action::Press)));
        }
        assert_eq!(rel.pop(), Some(k2));
        assert_eq!(rel.pop(), None);
    }
}
