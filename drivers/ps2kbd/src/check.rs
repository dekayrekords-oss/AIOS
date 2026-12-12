//! Fixtures the host tests and the guest both run.
//!
//! A failure is a `&'static str`. Nothing here panics: the guest prints the
//! string as a test reason and keeps booting on the serial console.

use crate::decode::Decoder;
use crate::key::{Action, Key, KeyEvent, Modifiers};
use crate::queue::{EventQueue, QUEUE_CAPACITY};
use crate::shell_byte;

/// Letters, digits, editing keys, modifiers, extended keys, malformed bytes,
/// the one-command line, the queue policy, and a bounded random recovery.
pub fn self_check() -> Result<(), &'static str> {
    letters_and_digits()?;
    editing_and_mods()?;
    extended_and_malformed()?;
    one_command()?;
    queue_drops_oldest()?;
    queue_keeps_release()?;
    enter_leaves_the_tail()?;
    random_recover(0xC0FF_EE01, 128)?;
    Ok(())
}

/// After `steps` arbitrary bytes, a full release leaves modifiers clear and the
/// next `A` is a single Press of `a`.
pub fn random_recover(seed: u32, steps: u32) -> Result<(), &'static str> {
    let mut dec = Decoder::new();
    let mut state = seed;
    for _ in 0..steps {
        dec.push(xorshift(&mut state) as u8);
    }
    dec.resync();
    release_tracked(&mut dec);
    if dec.caps_lock() {
        dec.push(0x3A);
        dec.push(0xBA);
    }
    if dec.caps_lock() {
        return Err("caps lock survived a toggle press");
    }
    if dec.mods().shift || dec.mods().ctrl || dec.mods().alt {
        return Err("modifier stuck after every tracked break");
    }
    if dec.pending_prefix() {
        return Err("prefix still pending after resync and breaks");
    }
    let Some(ev) = dec.push(0x1E) else {
        return Err("A make produced no event after recovery");
    };
    if ev.key != Key::A || ev.action != Action::Press {
        return Err("A make after recovery was not a fresh Press");
    }
    if shell_byte(ev) != Some(b'a') {
        return Err("A make after recovery was not lowercase a");
    }
    Ok(())
}

fn letters_and_digits() -> Result<(), &'static str> {
    // XT set 1 make codes, written here as the spec the decoder is checked
    // against rather than derived from it.
    const LETTERS: &[(u8, u8)] = &[
        (0x10, b'q'),
        (0x11, b'w'),
        (0x12, b'e'),
        (0x13, b'r'),
        (0x14, b't'),
        (0x15, b'y'),
        (0x16, b'u'),
        (0x17, b'i'),
        (0x18, b'o'),
        (0x19, b'p'),
        (0x1E, b'a'),
        (0x1F, b's'),
        (0x20, b'd'),
        (0x21, b'f'),
        (0x22, b'g'),
        (0x23, b'h'),
        (0x24, b'j'),
        (0x25, b'k'),
        (0x26, b'l'),
        (0x2C, b'z'),
        (0x2D, b'x'),
        (0x2E, b'c'),
        (0x2F, b'v'),
        (0x30, b'b'),
        (0x31, b'n'),
        (0x32, b'm'),
    ];
    let mut dec = Decoder::new();
    for &(make, ch) in LETTERS {
        let ev = press(&mut dec, make)?;
        if shell_byte(ev) != Some(ch) {
            return Err("letter make did not translate to its XT character");
        }
        if dec.push(make | 0x80).is_none() {
            return Err("letter break produced no release");
        }
    }
    for make in 0x02u8..=0x0B {
        let ev = press(&mut dec, make)?;
        let ch = shell_byte(ev).ok_or("digit make produced no text")?;
        let expect = if make == 0x0B {
            b'0'
        } else {
            b'0' + (make - 1)
        };
        if ch != expect {
            return Err("digit make did not translate to its XT digit");
        }
        dec.push(make | 0x80);
    }
    Ok(())
}

fn editing_and_mods() -> Result<(), &'static str> {
    let mut dec = Decoder::new();
    let enter = press(&mut dec, 0x1C)?;
    if enter.key != Key::Enter || shell_byte(enter) != Some(b'\n') {
        return Err("Enter");
    }
    // The release is not a second command.
    let rel = dec.push(0x9C).ok_or("Enter release missing")?;
    if shell_byte(rel).is_some() {
        return Err("Enter release produced a shell byte");
    }
    let bs = press(&mut dec, 0x0E)?;
    if shell_byte(bs) != Some(0x08) {
        return Err("Backspace");
    }
    dec.push(0x8E);
    let tab = press(&mut dec, 0x0F)?;
    if shell_byte(tab) != Some(b'\t') {
        return Err("Tab");
    }
    dec.push(0x8F);

    // Shift sticks until its break, and a second make is Repeat not a second Press.
    let shift = press(&mut dec, 0x2A)?;
    if shift.key != Key::LShift || !shift.mods.shift {
        return Err("Shift press");
    }
    let again = dec.push(0x2A).ok_or("Shift repeat missing")?;
    if again.action != Action::Repeat {
        return Err("held Shift was not Repeat");
    }
    let a = press(&mut dec, 0x1E)?;
    if shell_byte(a) != Some(b'A') {
        return Err("Shift+a");
    }
    // No break has been fed for Shift. It must still be down.
    if !dec.is_down(Key::LShift) || !dec.mods().shift {
        return Err("Shift released itself");
    }
    dec.push(0xAA);
    if dec.mods().shift {
        return Err("Shift break did not clear Shift");
    }
    let b = press(&mut dec, 0x30)?;
    if shell_byte(b) != Some(b'b') {
        return Err("b after Shift break");
    }
    dec.push(0xB0);
    dec.push(0x9E); // the Shift+a press is still down; release it before typematic

    // Typematic A: second make is Repeat, still one key, two shell bytes.
    let first = press(&mut dec, 0x1E)?;
    let second = dec.push(0x1E).ok_or("A repeat missing")?;
    if first.action != Action::Press || second.action != Action::Repeat {
        return Err("typematic A was not Press then Repeat");
    }
    if shell_byte(first) != Some(b'a') || shell_byte(second) != Some(b'a') {
        return Err("typematic A bytes");
    }
    dec.push(0x9E);

    // A break that was never pressed is not an event.
    let before = dec.spurious_releases();
    if dec.push(0x9E).is_some() {
        return Err("spurious A release emitted an event");
    }
    if dec.spurious_releases() != before + 1 {
        return Err("spurious release was not counted");
    }

    // Caps Lock toggles on Press only, affects letters, not digits.
    press(&mut dec, 0x3A)?;
    let cap_a = press(&mut dec, 0x1E)?;
    if shell_byte(cap_a) != Some(b'A') {
        return Err("Caps+a");
    }
    dec.push(0x9E);
    let repeat_caps = dec.push(0x3A).ok_or("Caps repeat missing")?;
    if repeat_caps.action != Action::Repeat || !dec.caps_lock() {
        return Err("Caps repeat toggled or was not Repeat");
    }
    let one = press(&mut dec, 0x02)?;
    if shell_byte(one) != Some(b'1') {
        return Err("Caps changed a digit");
    }
    dec.push(0x82);
    // Shift XOR Caps is lowercase.
    press(&mut dec, 0x2A)?;
    let xor = press(&mut dec, 0x1E)?;
    if shell_byte(xor) != Some(b'a') {
        return Err("Shift+Caps was not lowercase");
    }
    dec.push(0x9E);
    dec.push(0xAA);
    dec.push(0xBA); // Caps release does not toggle
    if !dec.caps_lock() {
        return Err("Caps release cleared Caps");
    }
    press(&mut dec, 0x3A)?; // toggle off
    dec.push(0xBA);
    if dec.caps_lock() {
        return Err("second Caps press did not clear Caps");
    }

    // Ctrl suppresses text and does not stick past its break.
    press(&mut dec, 0x1D)?;
    let ctrl_a = press(&mut dec, 0x1E)?;
    if shell_byte(ctrl_a).is_some() {
        return Err("Ctrl+a produced text");
    }
    if !dec.mods().ctrl {
        return Err("Ctrl was not held");
    }
    dec.push(0x9E);
    dec.push(0x9D);
    if dec.mods().ctrl {
        return Err("Ctrl break did not clear Ctrl");
    }

    // F1 is a real key with no text.
    let f1 = press(&mut dec, 0x3B)?;
    if f1.key != Key::F1 || shell_byte(f1).is_some() {
        return Err("F1");
    }
    dec.push(0xBB);
    Ok(())
}

fn extended_and_malformed() -> Result<(), &'static str> {
    let mut dec = Decoder::new();
    // Truncated E0 is not a key.
    if dec.push(0xE0).is_some() || !dec.pending_prefix() {
        return Err("truncated E0");
    }
    // The following byte is the extended byte, not a plain letter.
    let ext = dec.push(0x1E).ok_or("E0 1E vanished")?;
    if ext.key != Key::Unknown || shell_byte(ext).is_some() || dec.pending_prefix() {
        return Err("E0 1E decoded as the letter A");
    }
    // E0 E0 restarts the prefix; the byte after is extended Up, not Kp8.
    if dec.push(0xE0).is_some() {
        return Err("E0 emitted");
    }
    if dec.push(0xE0).is_some() || dec.prefix_restarts() == 0 {
        return Err("E0 E0 did not restart");
    }
    let up = dec.push(0x48).ok_or("E0 48 vanished")?;
    if up.key != Key::Up || !up.extended {
        return Err("E0 48 was not Up");
    }
    if shell_byte(up).is_some() {
        return Err("Up produced text");
    }
    dec.push(0xE0);
    dec.push(0xC8);
    // Unprefixed 0x48 is keypad 8, a different key.
    let kp = press(&mut dec, 0x48)?;
    if kp.key != Key::Kp8 || kp.extended || shell_byte(kp).is_some() {
        return Err("bare 48 was not Kp8");
    }
    dec.push(0xC8);

    // Arrows.
    for (make, key) in [
        (0x48u8, Key::Up),
        (0x50, Key::Down),
        (0x4B, Key::Left),
        (0x4D, Key::Right),
    ] {
        dec.push(0xE0);
        let ev = dec.push(make).ok_or("arrow missing")?;
        if ev.key != key {
            return Err("arrow identity");
        }
        dec.push(0xE0);
        dec.push(make | 0x80);
    }

    // Print Screen must not stick Shift: E0 2A E0 37 E0 B7 E0 AA.
    let before_shift = dec.is_down(Key::LShift);
    dec.push(0xE0);
    if dec.push(0x2A).is_some() || dec.is_down(Key::LShift) != before_shift {
        return Err("Print Screen fake shift");
    }
    dec.push(0xE0);
    let ps = dec.push(0x37).ok_or("Print Screen missing")?;
    if ps.key != Key::PrintScreen || dec.mods().shift {
        return Err("Print Screen touched Shift");
    }
    dec.push(0xE0);
    dec.push(0xB7);
    dec.push(0xE0);
    dec.push(0xAA);
    if dec.mods().shift || dec.is_down(Key::LShift) {
        return Err("Print Screen left Shift stuck");
    }
    let after = press(&mut dec, 0x1E)?;
    if shell_byte(after) != Some(b'a') {
        return Err("letter after Print Screen");
    }
    dec.push(0x9E);

    // Pause must not stick Ctrl.
    let pause = [0xE1u8, 0x1D, 0x45, 0xE1, 0x9D, 0xC5];
    let mut saw = false;
    for b in pause {
        if let Some(ev) = dec.push(b) {
            if ev.key != Key::Pause || saw {
                return Err("Pause sequence emitted an unexpected event");
            }
            saw = true;
        }
    }
    if !saw || dec.mods().ctrl || dec.is_down(Key::LCtrl) {
        return Err("Pause stuck Ctrl or produced no event");
    }
    let after_pause = press(&mut dec, 0x1E)?;
    if shell_byte(after_pause) != Some(b'a') {
        return Err("letter after Pause");
    }
    dec.push(0x9E);

    // Malformed bytes do not clear a held Shift and do not emit.
    press(&mut dec, 0x2A)?;
    let mal = dec.malformed();
    if dec.push(0x00).is_some() || dec.push(0xFF).is_some() {
        return Err("malformed byte emitted an event");
    }
    if dec.malformed() < mal + 2 || !dec.mods().shift {
        return Err("malformed byte cleared Shift or was not counted");
    }
    // A truncated prefix is abandoned by 0x00 without a key.
    dec.push(0xE0);
    if dec.push(0x00).is_some() || dec.pending_prefix() || !dec.mods().shift {
        return Err("0x00 did not recover a truncated E0");
    }
    // The break that follows the bad prefix is still the Shift break.
    let upper = press(&mut dec, 0x1E)?;
    if shell_byte(upper) != Some(b'A') || !dec.mods().shift {
        return Err("Shift did not survive a truncated E0");
    }
    dec.push(0x9E);
    dec.push(0xAA);
    if dec.mods().shift || dec.is_down(Key::LShift) {
        return Err("Shift break after a bad prefix did not release");
    }
    let lower = press(&mut dec, 0x1E)?;
    if shell_byte(lower) != Some(b'a') {
        return Err("letter after Shift break was not lowercase");
    }
    dec.push(0x9E);
    Ok(())
}

/// `h x l p`, three backspaces, `e l p`, one Enter: the line is `help` and
/// exactly one command byte was produced. Enter's break is not a second one.
fn one_command() -> Result<(), &'static str> {
    const BYTES: &[u8] = &[
        0x23, 0xA3, // h
        0x2D, 0xAD, // x
        0x26, 0xA6, // l
        0x19, 0x99, // p
        0x0E, 0x8E, 0x0E, 0x8E, 0x0E, 0x8E, // three backspaces
        0x12, 0x92, // e
        0x26, 0xA6, // l
        0x19, 0x99, // p
        0x1C, 0x9C, // enter press + break
    ];
    let mut dec = Decoder::new();
    let mut line = [0u8; 16];
    let mut len = 0usize;
    let mut submits = 0u32;
    for byte in BYTES {
        let Some(ev) = dec.push(*byte) else {
            continue;
        };
        match shell_byte(ev) {
            Some(b'\n') => submits += 1,
            Some(0x08) => len = len.saturating_sub(1),
            Some(ch) => {
                if let Some(slot) = line.get_mut(len) {
                    *slot = ch;
                    len += 1;
                }
            }
            None => {}
        }
    }
    if submits != 1 {
        return Err("key sequence did not submit exactly one command");
    }
    if &line[..len] != b"help" {
        return Err("edited line was not help");
    }
    Ok(())
}

fn queue_drops_oldest() -> Result<(), &'static str> {
    let mut q = EventQueue::new();
    let mut dec = Decoder::new();
    // 40 distinct letter presses would need releases; use repeats of A after
    // the first so every push is an event, and stamp them by counting.
    let first = dec.push(0x1E).ok_or("queue seed")?;
    q.push(first);
    for _ in 1..40 {
        let ev = dec.push(0x1E).ok_or("queue repeat")?;
        if ev.action != Action::Repeat {
            return Err("queue feed was not typematic Repeat");
        }
        q.push(ev);
    }
    if q.dropped() != 40 - QUEUE_CAPACITY as u32 {
        return Err("overflow drop count");
    }
    if q.len() != QUEUE_CAPACITY {
        return Err("queue not full after overflow");
    }
    // The first event was the Press. It is the oldest and must have been dropped.
    // The retained head is a Repeat, and we can still pop exactly CAP events.
    let head = q.pop().ok_or("empty after overflow")?;
    if head.action != Action::Repeat || head.key != Key::A {
        return Err("oldest retained event was not the newer Repeat");
    }
    let mut n = 1usize;
    while q.pop().is_some() {
        n += 1;
    }
    if n != QUEUE_CAPACITY {
        return Err("pop count after overflow");
    }
    Ok(())
}

fn queue_keeps_release() -> Result<(), &'static str> {
    let mut q = EventQueue::new();
    q.push(release(0));
    for _ in 1..QUEUE_CAPACITY {
        q.push(repeat_a());
    }
    q.push(repeat_a());
    if q.dropped() != 1 || q.len() != QUEUE_CAPACITY {
        return Err("release-retention drop count");
    }
    let head = q.pop().ok_or("empty after keeping a release")?;
    if head.action != Action::Release || head.key != Key::LShift {
        return Err("overflow dropped the Shift release and kept a Repeat");
    }

    let mut full = EventQueue::new();
    for _ in 0..QUEUE_CAPACITY {
        full.push(repeat_a());
    }
    full.push(release(1));
    if full.dropped() != 1 {
        return Err("newest release was not admitted");
    }
    for _ in 0..QUEUE_CAPACITY - 1 {
        let ev = full.pop().ok_or("short queue under pressure")?;
        if ev.action != Action::Repeat {
            return Err("pressure reordered a Repeat ahead of the release");
        }
    }
    let tail = full.pop().ok_or("release missing at the tail")?;
    if tail.action != Action::Release || tail.make != 1 {
        return Err("character pressure dropped the newest release");
    }

    let mut only = EventQueue::new();
    for i in 0..QUEUE_CAPACITY {
        only.push(release(i as u8));
    }
    only.push(release(QUEUE_CAPACITY as u8));
    if only.dropped() != 1 {
        return Err("all-release overflow did not drop");
    }
    let oldest = only.pop().ok_or("all-release queue empty")?;
    if oldest.make != 1 {
        return Err("all-release overflow did not drop the oldest release");
    }
    only.clear();
    if only.dropped() != 0 || !only.is_empty() {
        return Err("clear did not reset the drop counter");
    }
    Ok(())
}

/// Enter in the middle of a queued burst submits once. Bytes after that Enter
/// stay queued for the next line.
fn enter_leaves_the_tail() -> Result<(), &'static str> {
    const BYTES: &[u8] = &[
        0x23, 0xA3, // h
        0x17, 0x97, // i
        0x1C, 0x9C, // enter
        0x2D, 0xAD, // x
    ];
    let mut dec = Decoder::new();
    let mut q = EventQueue::new();
    for byte in BYTES {
        if let Some(ev) = dec.push(*byte) {
            q.push(ev);
        }
    }
    let mut line = [0u8; 8];
    let mut n = 0usize;
    let mut submits = 0u32;
    while let Some(ev) = q.pop() {
        match shell_byte(ev) {
            Some(b'\n') => {
                submits += 1;
                break;
            }
            Some(ch) if n < line.len() => {
                line[n] = ch;
                n += 1;
            }
            Some(_) | None => {}
        }
    }
    if submits != 1 || &line[..n] != b"hi" {
        return Err("Enter in a queued burst did not submit exactly hi");
    }
    let mut tail = [0u8; 4];
    let mut tn = 0usize;
    let mut extra_submits = 0u32;
    while let Some(ev) = q.pop() {
        match shell_byte(ev) {
            Some(b'\n') => extra_submits += 1,
            Some(ch) if tn < tail.len() => {
                tail[tn] = ch;
                tn += 1;
            }
            Some(_) | None => {}
        }
    }
    if extra_submits != 0 || &tail[..tn] != b"x" {
        return Err("bytes after Enter were not left for the next line");
    }
    Ok(())
}

fn release(make: u8) -> KeyEvent {
    KeyEvent {
        key: Key::LShift,
        action: Action::Release,
        mods: Modifiers::default(),
        extended: false,
        make,
    }
}

fn repeat_a() -> KeyEvent {
    KeyEvent {
        key: Key::A,
        action: Action::Repeat,
        mods: Modifiers::default(),
        extended: false,
        make: 0x1E,
    }
}

fn press(dec: &mut Decoder, make: u8) -> Result<crate::key::KeyEvent, &'static str> {
    dec.push(make).ok_or("expected a key event")
}

fn release_tracked(dec: &mut Decoder) {
    let mut make = 0x01u8;
    while make <= 0x58 {
        dec.push(make | 0x80);
        dec.push(0xE0);
        dec.push(make | 0x80);
        make += 1;
    }
    dec.resync();
}

fn xorshift(state: &mut u32) -> u32 {
    let mut x = *state;
    if x == 0 {
        x = 0xA5A5_1234;
    }
    x ^= x << 13;
    x ^= x >> 17;
    x ^= x << 5;
    *state = x;
    x
}
