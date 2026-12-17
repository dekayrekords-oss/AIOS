//! Host integration checks for the desktop input path.
//!
//! The workflow extracts the production functions at the pinned source SHA:
//!   AIOS_DESKTOP_POLL_PATH  <- input::poll_shell_byte
//!   AIOS_FOCUS_CHORD_PATH   <- desktop::wm::is_focus_chord
//!   AIOS_LAUNCHER_DRAIN_PATH <- desktop::launcher::drain_consumed
//!   AIOS_MOUSE_PACKET_PATH  <- input::i8042::push_mouse_packet
//!   AIOS_AUX_RING_PATH      <- the i8042 aux ring and its three operations
//!
//! Only device and window/session endpoints are modeled. Routing, focus-chord
//! recognition, launcher draining, packet fan-out and aux loss recovery are the
//! real kernel source included below, not copies in this fixture.

use aios_ps2kbd::{
    Action, InputEvent, Key, KeyEvent, Modifiers, MouseButton, MousePacket,
};
use std::cell::RefCell;
use std::collections::VecDeque;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Call {
    Pointer { dx: i32, dy: i32, buttons: u8 },
    Key(KeyEvent),
    Route(u8),
    SessionPoll,
    FallbackPoll,
    NoteRouted,
}

#[derive(Default)]
struct Model {
    running: bool,
    focused: bool,
    events: VecDeque<InputEvent>,
    fallback_bytes: VecDeque<u8>,
    session_bytes: VecDeque<u8>,
    consume: VecDeque<bool>,
    calls: Vec<Call>,
    buttons: u8,
}

thread_local! {
    static MODEL: RefCell<Model> = RefCell::new(Model::default());
}

fn model<T>(f: impl FnOnce(&mut Model) -> T) -> T {
    MODEL.with(|m| f(&mut m.borrow_mut()))
}

fn reset(running: bool, focused: bool) {
    model(|m| {
        *m = Model {
            running,
            focused,
            ..Model::default()
        }
    });
}

fn queue_events(events: impl IntoIterator<Item = InputEvent>) {
    model(|m| m.events.extend(events));
}

fn queue_session_bytes(bytes: impl IntoIterator<Item = u8>) {
    model(|m| m.session_bytes.extend(bytes));
}

fn queue_fallback_bytes(bytes: impl IntoIterator<Item = u8>) {
    model(|m| m.fallback_bytes.extend(bytes));
}

fn consume_launcher_bytes(decisions: impl IntoIterator<Item = bool>) {
    model(|m| m.consume.extend(decisions));
}

fn calls() -> Vec<Call> {
    model(|m| m.calls.clone())
}

fn queued_event_count() -> usize {
    model(|m| m.events.len())
}

mod desktop {
    pub mod session {
        use crate::{model, Call};

        pub fn is_running() -> bool {
            model(|m| m.running)
        }

        pub fn poll_key() -> Option<u8> {
            model(|m| {
                m.calls.push(Call::SessionPoll);
                m.session_bytes.pop_front()
            })
        }

        pub fn route_key(byte: u8) -> Option<u8> {
            model(|m| {
                m.calls.push(Call::Route(byte));
                if m.consume.pop_front().unwrap_or(false) {
                    None
                } else {
                    Some(byte)
                }
            })
        }
    }

    pub mod wm {
        use aios_ps2kbd::{Key, KeyEvent};
        use crate::{model, Call};

        pub struct PointerState {
            pub buttons: u8,
        }

        pub fn focused() -> Option<u32> {
            model(|m| if m.focused { Some(1) } else { None })
        }

        pub fn pointer_state() -> PointerState {
            PointerState {
                buttons: model(|m| m.buttons),
            }
        }

        pub fn handle_pointer(dx: i32, dy: i32, buttons: u8) {
            model(|m| {
                m.buttons = buttons;
                m.calls.push(Call::Pointer { dx, dy, buttons });
            });
        }

        pub fn handle_key(event: &KeyEvent) -> Option<u32> {
            model(|m| m.calls.push(Call::Key(*event)));
            focused()
        }

        include!(env!("AIOS_FOCUS_CHORD_PATH"));
    }

    pub mod launcher {
        include!(env!("AIOS_LAUNCHER_DRAIN_PATH"));
    }
}

mod input {
    mod i8042 {
        use aios_ps2kbd::InputEvent;
        use crate::{model, Call};

        pub fn drain_input_events<F: FnMut(InputEvent)>(mut f: F) -> u32 {
            let mut handed = 0;
            loop {
                let event = model(|m| m.events.pop_front());
                let Some(event) = event else {
                    break;
                };
                f(event);
                handed += 1;
            }
            handed
        }

        pub fn poll_shell_byte() -> Option<u8> {
            model(|m| {
                m.calls.push(Call::FallbackPoll);
                m.fallback_bytes.pop_front()
            })
        }

        pub fn note_routed_byte() {
            model(|m| m.calls.push(Call::NoteRouted));
        }
    }

    include!(env!("AIOS_DESKTOP_POLL_PATH"));
}

mod mouse_packet {
    use aios_ps2kbd::{InputEvent, InputQueue, MouseButton, MousePacket};

    pub struct Driver {
        queue: InputQueue,
        buttons: u8,
    }

    impl Driver {
        pub fn new() -> Self {
            Self {
                queue: InputQueue::new(),
                buttons: 0,
            }
        }
    }

    include!(env!("AIOS_MOUSE_PACKET_PATH"));

    pub fn emit(driver: &mut Driver, packet: MousePacket) -> Vec<InputEvent> {
        push_mouse_packet(driver, packet);
        let mut events = Vec::new();
        while let Some(event) = driver.queue.pop() {
            events.push(event);
        }
        events
    }
}

mod aux_ring {
    use core::sync::atomic::{
        AtomicBool, AtomicU32, AtomicU8, AtomicUsize, Ordering,
    };

    include!(env!("AIOS_AUX_RING_PATH"));

    pub const CAPACITY: usize = AUX_QUEUE_CAPACITY;

    pub fn reset() {
        AUX_READ.store(0, Ordering::Relaxed);
        AUX_WRITE.store(0, Ordering::Relaxed);
        AUX_DROPPED.store(0, Ordering::Relaxed);
        for flag in &AUX_RESYNC {
            flag.store(false, Ordering::Relaxed);
        }
    }

    pub fn push(byte: u8) {
        aux_push(byte);
    }

    pub fn pop() -> Option<(u8, bool)> {
        aux_pop()
    }

    pub fn clear() {
        aux_clear();
    }

    pub fn write_index() -> usize {
        AUX_WRITE.load(Ordering::Relaxed)
    }

    pub fn dropped() -> u32 {
        AUX_DROPPED.load(Ordering::Relaxed)
    }
}

fn key(key: Key, action: Action, alt: bool) -> KeyEvent {
    KeyEvent {
        key,
        action,
        mods: Modifiers {
            alt,
            ..Modifiers::default()
        },
        extended: false,
        make: 0,
    }
}

#[test]
fn desktop_motion_and_buttons_reach_the_wm_in_order() {
    reset(true, true);
    queue_events([
        InputEvent::PointerMove { dx: 3, dy: -2 },
        InputEvent::Button {
            button: MouseButton::Left,
            pressed: true,
        },
        InputEvent::PointerMove { dx: 1, dy: 4 },
        InputEvent::Button {
            button: MouseButton::Left,
            pressed: false,
        },
    ]);

    assert_eq!(input::poll_shell_byte(), None);
    assert_eq!(
        calls(),
        vec![
            Call::Pointer {
                dx: 3,
                dy: -2,
                buttons: 0,
            },
            Call::Pointer {
                dx: 0,
                dy: 0,
                buttons: 1,
            },
            Call::Pointer {
                dx: 1,
                dy: 4,
                buttons: 1,
            },
            Call::Pointer {
                dx: 0,
                dy: 0,
                buttons: 0,
            },
            Call::SessionPoll,
        ]
    );
}

#[test]
fn desktop_keys_preserve_focus_chords_releases_and_launcher_ownership() {
    reset(true, true);
    let alt_tab = key(Key::Tab, Action::Press, true);
    let a = key(Key::A, Action::Press, false);
    let a_release = key(Key::A, Action::Release, false);
    let tab = key(Key::Tab, Action::Press, false);
    let b = key(Key::B, Action::Press, false);
    queue_events([
        InputEvent::Key(alt_tab),
        InputEvent::Key(a),
        InputEvent::Key(a_release),
        InputEvent::Key(tab),
        InputEvent::Key(b),
    ]);
    queue_session_bytes([b'a', b'b']);
    consume_launcher_bytes([false, true, false]);

    assert_eq!(input::poll_shell_byte(), Some(b'a'));
    assert_eq!(input::poll_shell_byte(), Some(b'b'));
    assert_eq!(input::poll_shell_byte(), None);
    assert_eq!(
        calls(),
        vec![
            Call::Key(alt_tab),
            Call::Route(b'a'),
            Call::Key(a),
            Call::Key(a_release),
            Call::Route(b'\t'),
            Call::Route(b'b'),
            Call::Key(b),
            Call::SessionPoll,
            Call::NoteRouted,
            Call::SessionPoll,
            Call::NoteRouted,
            Call::SessionPoll,
        ]
    );
}

#[test]
fn no_focus_fallback_drains_consumed_bytes_and_preserves_session_priority() {
    reset(true, false);
    queue_events([InputEvent::PointerMove { dx: 9, dy: 9 }]);
    queue_fallback_bytes([b'\t', b'x']);
    consume_launcher_bytes([true, false]);

    assert_eq!(input::poll_shell_byte(), Some(b'x'));
    assert_eq!(
        calls(),
        vec![
            Call::SessionPoll,
            Call::FallbackPoll,
            Call::Route(b'\t'),
            Call::SessionPoll,
            Call::FallbackPoll,
            Call::Route(b'x'),
        ]
    );
    assert_eq!(
        queued_event_count(),
        1,
        "the no-focus branch must not drain and drop the unified queue"
    );

    reset(true, false);
    queue_session_bytes([b's']);
    queue_fallback_bytes([b'k']);
    assert_eq!(input::poll_shell_byte(), Some(b's'));
    assert_eq!(calls(), vec![Call::SessionPoll, Call::Route(b's')]);
}

#[test]
fn mouse_packets_emit_motion_before_edges_and_only_changed_buttons() {
    let mut driver = mouse_packet::Driver::new();
    assert_eq!(
        mouse_packet::emit(
            &mut driver,
            MousePacket {
                dx: 4,
                dy: -3,
                buttons: 1,
            },
        ),
        vec![
            InputEvent::PointerMove { dx: 4, dy: -3 },
            InputEvent::Button {
                button: MouseButton::Left,
                pressed: true,
            },
        ]
    );
    assert!(mouse_packet::emit(
        &mut driver,
        MousePacket {
            dx: 0,
            dy: 0,
            buttons: 1,
        },
    )
    .is_empty());
    assert_eq!(
        mouse_packet::emit(
            &mut driver,
            MousePacket {
                dx: 1,
                dy: 2,
                buttons: 2,
            },
        ),
        vec![
            InputEvent::PointerMove { dx: 1, dy: 2 },
            InputEvent::Button {
                button: MouseButton::Left,
                pressed: false,
            },
            InputEvent::Button {
                button: MouseButton::Right,
                pressed: true,
            },
        ]
    );
}

#[test]
fn aux_ring_marks_the_first_byte_after_a_drop_for_resync() {
    aux_ring::reset();
    for byte in 0..aux_ring::CAPACITY - 1 {
        aux_ring::push(byte as u8);
    }
    assert_eq!(aux_ring::dropped(), 0);

    aux_ring::push(0xee);
    assert_eq!(aux_ring::dropped(), 1);
    for byte in 0..aux_ring::CAPACITY - 1 {
        assert_eq!(aux_ring::pop(), Some((byte as u8, false)));
    }

    aux_ring::push(0xab);
    assert_eq!(aux_ring::pop(), Some((0xab, true)));
    assert_eq!(aux_ring::pop(), None);
    assert_eq!(aux_ring::dropped(), 1);
}

#[test]
fn aux_clear_discards_published_bytes_without_rewinding_the_producer() {
    aux_ring::reset();
    aux_ring::push(0x11);
    aux_ring::push(0x22);
    let write_before = aux_ring::write_index();
    assert_eq!(write_before, 2);
    aux_ring::clear();
    assert_eq!(aux_ring::write_index(), write_before);
    assert_eq!(aux_ring::pop(), None);

    aux_ring::push(0x33);
    assert_eq!(aux_ring::write_index(), write_before + 1);
    assert_eq!(aux_ring::pop(), Some((0x33, false)));
    assert_eq!(aux_ring::pop(), None);
    assert_eq!(aux_ring::dropped(), 0);
}
