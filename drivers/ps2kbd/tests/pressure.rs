//! Device-queue pressure, a queued Enter, and separate service timings.
//!
//! QEMU 10 `ps2_queue` (`hw/input/ps2.c`) keeps at most 16 bytes and returns
//! without storing a new byte when that queue is full. The bytes that remain
//! are the oldest. A break that does not fit never reaches the decoder, so
//! the event queue's release policy cannot clear that modifier.

use std::time::Instant;

use aios_ps2kbd::{shell_byte, Decoder, EventQueue, Key, QUEUE_CAPACITY};

const DEVICE_QUEUE: usize = 16;

struct DeviceQueue {
    buf: [u8; DEVICE_QUEUE],
    len: usize,
    dropped: u32,
}

impl DeviceQueue {
    fn new() -> Self {
        Self {
            buf: [0; DEVICE_QUEUE],
            len: 0,
            dropped: 0,
        }
    }

    /// QEMU drops the new byte. It does not discard an older one.
    fn push(&mut self, byte: u8) {
        if self.len >= DEVICE_QUEUE {
            self.dropped = self.dropped.saturating_add(1);
            return;
        }
        self.buf[self.len] = byte;
        self.len += 1;
    }
}

fn drain(q: &mut DeviceQueue, dec: &mut Decoder, events: &mut EventQueue) {
    for i in 0..q.len {
        if let Some(ev) = dec.push(q.buf[i]) {
            events.push(ev);
        }
    }
    q.len = 0;
}

#[test]
fn full_device_queue_drops_a_shift_break_before_decode() {
    let mut hw = DeviceQueue::new();
    hw.push(0x2A); // Shift make
    for _ in 0..15 {
        hw.push(0x1E); // 'a' make, filling the 16-byte device queue
    }
    assert_eq!(hw.len, 16);
    hw.push(0xAA); // Shift break does not fit
    assert_eq!(hw.dropped, 1);
    assert_eq!(hw.len, 16);

    let mut dec = Decoder::new();
    let mut events = EventQueue::new();
    drain(&mut hw, &mut dec, &mut events);
    assert!(dec.mods().shift, "a dropped break left Shift down");

    let mut letters = 0u32;
    let mut saw_release = false;
    while let Some(ev) = events.pop() {
        if ev.action == aios_ps2kbd::Action::Release {
            saw_release = true;
        }
        if shell_byte(ev) == Some(b'A') {
            letters += 1;
        }
        if shell_byte(ev) == Some(b'a') {
            panic!("Shift was clear while the break was still in the device queue");
        }
    }
    assert!(!saw_release);
    assert_eq!(letters, 15);

    // The break arrives only after the guest has drained the controller.
    if let Some(ev) = dec.push(0xAA) {
        events.push(ev);
    }
    assert!(!dec.mods().shift);
    let next = dec.push(0x1E).expect("a after the late break");
    assert_eq!(shell_byte(next), Some(b'a'));
    assert_eq!(next.key, Key::A);
}

#[test]
fn enter_in_a_full_device_queue_submits_once_and_keeps_the_tail() {
    let mut hw = DeviceQueue::new();
    // h, i, Enter, then more makes than the queue can hold.
    for byte in [0x23u8, 0x17, 0x1C] {
        hw.push(byte);
    }
    for _ in 0..20 {
        hw.push(0x2D); // 'x' make
    }
    assert_eq!(hw.dropped, 7); // 3 + 20 - 16
    assert_eq!(hw.len, 16);

    let mut dec = Decoder::new();
    let mut events = EventQueue::new();
    drain(&mut hw, &mut dec, &mut events);

    let mut line = Vec::new();
    let mut submits = 0u32;
    let mut tail = Vec::new();
    let mut after = false;
    while let Some(ev) = events.pop() {
        match shell_byte(ev) {
            Some(b'\n') => {
                submits += 1;
                after = true;
            }
            Some(ch) if !after => line.push(ch),
            Some(ch) => tail.push(ch),
            None => {}
        }
    }
    assert_eq!(submits, 1);
    assert_eq!(line, b"hi");
    assert_eq!(tail.len(), 13); // 16 queued bytes minus h, i, Enter
    assert!(tail.iter().all(|ch| *ch == b'x'));
    assert!(events.dropped() == 0);
    assert!(events.len() <= QUEUE_CAPACITY);
}

#[test]
fn service_submit_and_present_are_separate_costs() {
    let paints = 1_000u32;
    let mut dec = Decoder::new();
    let started = Instant::now();
    let mut produced = 0u32;
    for _ in 0..paints {
        // One poll budget: 16 device bytes, eight make/break pairs of 'a'.
        for _ in 0..8 {
            if dec.push(0x1E).is_some() {
                produced += 1;
            }
            let _ = dec.push(0x9E);
        }
    }
    let service = started.elapsed();

    let mut q = EventQueue::new();
    let mut dec = Decoder::new();
    for byte in [0x23u8, 0xA3, 0x17, 0x97, 0x1C, 0x9C] {
        if let Some(ev) = dec.push(byte) {
            q.push(ev);
        }
    }
    let started = Instant::now();
    let mut submits = 0u32;
    let mut bytes = 0u32;
    for _ in 0..paints {
        let mut again = EventQueue::new();
        while let Some(ev) = q.pop() {
            again.push(ev);
            match shell_byte(ev) {
                Some(b'\n') => submits += 1,
                Some(_) => bytes += 1,
                None => {}
            }
        }
        q = again;
    }
    let submit = started.elapsed();

    eprintln!("service: decode {paints} polls x 16 bytes = {service:?} events={produced}");
    eprintln!(
        "submit: shell_byte {paints} lines of hi+Enter = {submit:?} submits={submits} bytes={bytes}"
    );
    assert_eq!(produced, paints * 8);
    assert_eq!(submits, paints);
    assert_eq!(bytes, paints * 2);
    assert!(service.as_nanos() > 0);
    assert!(submit.as_nanos() > 0);
}
