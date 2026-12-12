//! What overflow can and cannot repair.
//!
//! A byte that never reaches the decoder is gone. `resync` drops a truncated
//! prefix only. It does not invent a key release. Replacing the decoder
//! clears modifiers because the session started over, not because the lost
//! scan code was recovered.
//!
//! The event queue is different. Decode updates modifiers before the event
//! is queued, and overflow drops a non-release first. A Shift break that
//! was decoded is still in the queue while character events are discarded.
//! The shell can miss characters. It does not stick Shift for that reason.

use aios_ps2kbd::{shell_byte, Action, Decoder, EventQueue, Key, QUEUE_CAPACITY};

#[test]
fn resync_drops_a_truncated_prefix_and_leaves_shift_down() {
    let mut dec = Decoder::new();
    dec.push(0x2A);
    dec.push(0xE0);
    assert!(dec.pending_prefix());
    dec.resync();
    assert!(!dec.pending_prefix());
    assert!(dec.mods().shift);
    let letter = dec.push(0x1E).unwrap();
    assert_eq!(shell_byte(letter), Some(b'A'));
    dec.push(0x9E);
    dec.push(0xAA);
    assert!(!dec.mods().shift);
    assert_eq!(shell_byte(dec.push(0x1E).unwrap()), Some(b'a'));
}

#[test]
fn e0_e0_restarts_the_prefix_and_does_not_emit() {
    let mut dec = Decoder::new();
    assert!(dec.push(0xE0).is_none());
    assert!(dec.push(0xE0).is_none());
    assert!(dec.pending_prefix());
    assert_eq!(dec.prefix_restarts(), 1);
    let up = dec.push(0x48).unwrap();
    assert_eq!(up.key, Key::Up);
    assert!(up.extended);
}

#[test]
fn malformed_byte_does_not_release_shift() {
    let mut dec = Decoder::new();
    dec.push(0x2A);
    let before = dec.malformed();
    assert!(dec.push(0x00).is_none());
    assert!(dec.push(0xFF).is_none());
    assert!(dec.malformed() > before);
    assert!(dec.mods().shift);
    assert_eq!(shell_byte(dec.push(0x1E).unwrap()), Some(b'A'));
}

#[test]
fn lost_device_break_stays_lost_until_a_real_break_or_a_new_session() {
    let mut dec = Decoder::new();
    dec.push(0x2A);
    // The 16-byte device queue dropped 0xAA. Nothing in this crate can see it.
    assert!(dec.mods().shift);
    dec.resync();
    assert!(dec.mods().shift, "resync must not invent the lost break");
    assert_eq!(shell_byte(dec.push(0x1E).unwrap()), Some(b'A'));
    dec.push(0x9E);

    // A new decoder is the shell-session reset (`arm_shell`). It forgets
    // Shift even if the physical key is still down. That is a new session,
    // not a reconstruction of the dropped byte.
    let fresh = Decoder::new();
    assert!(!fresh.mods().shift);
    assert_eq!(shell_byte(fresh_press_a(&fresh)), Some(b'a'));

    dec.push(0xAA);
    assert!(!dec.mods().shift);
    assert_eq!(shell_byte(dec.push(0x1E).unwrap()), Some(b'a'));
}

fn fresh_press_a(dec: &Decoder) -> aios_ps2kbd::KeyEvent {
    let mut owned = dec.clone();
    owned.push(0x1E).unwrap()
}

#[test]
fn event_queue_saturation_drops_presses_and_keeps_the_decoded_shift_break() {
    let mut dec = Decoder::new();
    let mut q = EventQueue::new();
    q.push(dec.push(0x2A).unwrap());
    for _ in 0..QUEUE_CAPACITY + 8 {
        q.push(dec.push(0x1E).unwrap());
    }
    let release = dec.push(0xAA).unwrap();
    assert_eq!(release.action, Action::Release);
    assert!(!release.mods.shift);
    q.push(release);
    assert!(q.dropped() >= 1);
    assert!(!dec.mods().shift);

    let mut saw_release = false;
    let mut chars = 0u32;
    while let Some(ev) = q.pop() {
        if ev.action == Action::Release && ev.key == Key::LShift {
            saw_release = true;
            assert!(!ev.mods.shift);
        }
        if shell_byte(ev) == Some(b'A') || shell_byte(ev) == Some(b'a') {
            chars += 1;
        }
    }
    assert!(
        saw_release,
        "the decoded Shift break must survive character pressure"
    );
    assert!(
        chars < (QUEUE_CAPACITY + 8) as u32,
        "some presses were dropped"
    );
    // The next letter is lowercase because the break was decoded, even
    // though some earlier press events never reached the consumer.
    assert_eq!(shell_byte(dec.push(0x1E).unwrap()), Some(b'a'));
}

#[test]
fn all_release_overflow_drops_the_oldest_release_event_only() {
    let mut q = EventQueue::new();
    for i in 0..QUEUE_CAPACITY {
        q.push(release(i as u8));
    }
    q.push(release(QUEUE_CAPACITY as u8));
    assert_eq!(q.dropped(), 1);
    let oldest = q.pop().unwrap();
    assert_eq!(
        oldest.make, 1,
        "the oldest release event is the one that was lost"
    );
    // Decoder state is not in this queue. A release already applied there
    // stays applied. The loss is the consumer's view of that one key-up.
}

fn release(make: u8) -> aios_ps2kbd::KeyEvent {
    aios_ps2kbd::KeyEvent {
        key: Key::A,
        action: Action::Release,
        mods: aios_ps2kbd::Modifiers::default(),
        extended: false,
        make,
    }
}
