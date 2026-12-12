//! Controls that fail when the decoder lies about releases, modifiers,
//! duplicates, or extended sequences. The scripted fixture also runs in the guest.

use aios_ps2kbd::{
    scan_byte, shell_byte, Action, Class, Classifier, Decoder, Key, STATUS_AUX, STATUS_OBF,
};

#[test]
fn guest_fixture_passes() {
    aios_ps2kbd::self_check().expect("self_check");
}

#[test]
fn longer_random_stream_recovers() {
    aios_ps2kbd::random_recover(0x1234_5678, 4096).expect("recover");
    aios_ps2kbd::random_recover(1, 4096).expect("recover seed 1");
    aios_ps2kbd::random_recover(0xFFFF_FFFF, 2048).expect("recover seed max");
}

#[test]
fn missing_release_does_not_invent_one_and_modifier_stays() {
    let mut dec = Decoder::new();
    let shift = dec.push(0x2A).unwrap();
    assert_eq!(shift.action, Action::Press);
    assert!(dec.push(0x1E).unwrap().mods.shift);
    // No break bytes at all.
    assert!(dec.is_down(Key::LShift));
    assert!(dec.is_down(Key::A));
    assert_eq!(dec.spurious_releases(), 0);
    let b = dec.push(0x30).unwrap();
    assert_eq!(b.key, Key::B);
    assert_eq!(b.action, Action::Press);
    assert_eq!(shell_byte(b), Some(b'B'));
    assert!(dec.mods().shift, "shift must stay until its own break");
}

#[test]
fn duplicate_make_is_repeat_not_a_second_press() {
    let mut dec = Decoder::new();
    assert_eq!(dec.push(0x1E).unwrap().action, Action::Press);
    assert_eq!(dec.push(0x1E).unwrap().action, Action::Repeat);
    assert_eq!(dec.push(0x1E).unwrap().action, Action::Repeat);
    assert_eq!(dec.push(0x9E).unwrap().action, Action::Release);
    assert!(
        dec.push(0x9E).is_none(),
        "second break is not another release"
    );
    assert_eq!(dec.push(0x1E).unwrap().action, Action::Press);
}

#[test]
fn extended_up_is_not_keypad_8() {
    let mut dec = Decoder::new();
    dec.push(0xE0);
    let up = dec.push(0x48).unwrap();
    assert_eq!(up.key, Key::Up);
    assert!(up.extended);
    assert_ne!(up.key, Key::Kp8);
    dec.push(0xE0);
    dec.push(0xC8);
    let kp = dec.push(0x48).unwrap();
    assert_eq!(kp.key, Key::Kp8);
    assert!(!kp.extended);
}

#[test]
fn punctuation_shift_and_caps_policy() {
    let pairs = [
        (0x0Cu8, b'-', b'_'),
        (0x0D, b'=', b'+'),
        (0x1A, b'[', b'{'),
        (0x1B, b']', b'}'),
        (0x2B, b'\\', b'|'),
        (0x27, b';', b':'),
        (0x28, b'\'', b'"'),
        (0x29, b'`', b'~'),
        (0x33, b',', b'<'),
        (0x34, b'.', b'>'),
        (0x35, b'/', b'?'),
        (0x02, b'1', b'!'),
        (0x0B, b'0', b')'),
    ];
    for (make, plain, shifted) in pairs {
        let mut dec = Decoder::new();
        let ev = dec.push(make).unwrap();
        assert_eq!(shell_byte(ev), Some(plain), "make {make:#04x}");
        dec.push(make | 0x80);
        dec.push(0x2A);
        let ev = dec.push(make).unwrap();
        assert_eq!(shell_byte(ev), Some(shifted), "shifted {make:#04x}");
    }
    // Right shift works the same, and space ignores shift and caps.
    let mut dec = Decoder::new();
    dec.push(0x36);
    let sp = dec.push(0x39).unwrap();
    assert_eq!(shell_byte(sp), Some(b' '));
    dec.push(0xB9);
    dec.push(0xB6);
    dec.push(0x3A);
    let sp = dec.push(0x39).unwrap();
    assert_eq!(shell_byte(sp), Some(b' '), "caps must not change space");
}

#[test]
fn controller_bytes_are_not_scan_codes() {
    let mut c = Classifier::new();
    // 0x45 would be Num Lock if it were fed to the decoder.
    c.arm_controller();
    // A mouse byte must not satisfy the wait.
    assert_eq!(c.classify(STATUS_OBF | STATUS_AUX, 0x1E), Class::Aux(0x1E));
    assert_eq!(c.classify(STATUS_OBF, 0x45), Class::Controller(0x45));
    assert_eq!(scan_byte(Class::Controller(0x45)), None);
    assert_eq!(scan_byte(Class::Aux(0x1E)), None);

    c.arm_ack();
    assert_eq!(c.classify(STATUS_OBF, 0xFA), Class::Ack);
    assert_eq!(scan_byte(Class::Ack), None);

    // 0xAA is Left Shift's break when it is a scan code, and BAT when it is a reply.
    c.arm_ack();
    assert_eq!(c.classify(STATUS_OBF, 0xAA), Class::AckMismatch(0xAA));
    assert_eq!(scan_byte(Class::AckMismatch(0xAA)), None);

    // Idle traffic is a scan code, and only then.
    assert_eq!(c.classify(STATUS_OBF, 0x1E), Class::Scan(0x1E));
    assert_eq!(scan_byte(Class::Scan(0x1E)), Some(0x1E));

    let dec = Decoder::new();
    assert!(!dec.is_down(Key::NumLock));
    assert!(!dec.is_down(Key::LShift));
}

#[test]
fn right_alt_suppresses_text_until_break() {
    let mut dec = Decoder::new();
    dec.push(0xE0);
    let alt = dec.push(0x38).unwrap();
    assert_eq!(alt.key, Key::RAlt);
    assert!(alt.mods.alt);
    let a = dec.push(0x1E).unwrap();
    assert!(shell_byte(a).is_none());
    dec.push(0x9E);
    dec.push(0xE0);
    dec.push(0xB8);
    let b = dec.push(0x30).unwrap();
    assert_eq!(shell_byte(b), Some(b'b'));
}
