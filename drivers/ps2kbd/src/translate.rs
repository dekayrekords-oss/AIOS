//! US QWERTY text, separate from key identity.
//!
//! # Layout and encoding limits
//!
//! * Layout is US QWERTY. No other layout, no AltGr, no dead keys.
//! * Encoding is ASCII. The only bytes produced are `0x20..=0x7E`, plus the
//!   three editing bytes from [`shell_byte`]: Enter `0x0A`, Backspace `0x08`,
//!   Tab `0x09`.
//! * Letters follow `shift XOR caps_lock`. Digits and punctuation follow Shift
//!   only; Caps Lock does not turn `1` into `!`.
//! * Ctrl or Alt suppresses text. Enter, Backspace, and Tab still produce
//!   their editing bytes, so a stuck Ctrl does not also swallow the key that
//!   submits a line.
//! * Arrows, function keys, navigation, Pause, Print Screen, modifiers, locks,
//!   and the keypad produce no text. Num Lock is not interpreted.
//! * [`Key::Unknown`] produces no text.

use crate::key::{Action, Key, KeyEvent, Modifiers};

/// ASCII for a text key, or `None` when the key does not insert a character.
pub fn translate(key: Key, mods: Modifiers) -> Option<u8> {
    if mods.ctrl || mods.alt {
        return None;
    }
    if let Some(lower) = letter(key) {
        let upper = mods.shift ^ mods.caps_lock;
        return Some(if upper {
            lower.to_ascii_uppercase()
        } else {
            lower
        });
    }
    if key == Key::Space {
        return Some(b' ');
    }
    let (plain, shifted) = punctuation(key)?;
    Some(if mods.shift { shifted } else { plain })
}

/// The byte the boot shell's line editor already understands.
///
/// Releases never produce a byte. A Press and a Repeat of the same text key
/// produce the same byte, which is what typematic repeat means for a console.
/// One Enter Press is one `0x0A`, which the shell runs as one command. The
/// matching Enter Release is not a second command.
pub fn shell_byte(event: KeyEvent) -> Option<u8> {
    if event.action == Action::Release {
        return None;
    }
    match event.key {
        Key::Enter | Key::KpEnter => return Some(b'\n'),
        Key::Backspace => return Some(0x08),
        Key::Tab => return Some(b'\t'),
        _ => {}
    }
    translate(event.key, event.mods)
}

fn letter(key: Key) -> Option<u8> {
    Some(match key {
        Key::A => b'a',
        Key::B => b'b',
        Key::C => b'c',
        Key::D => b'd',
        Key::E => b'e',
        Key::F => b'f',
        Key::G => b'g',
        Key::H => b'h',
        Key::I => b'i',
        Key::J => b'j',
        Key::K => b'k',
        Key::L => b'l',
        Key::M => b'm',
        Key::N => b'n',
        Key::O => b'o',
        Key::P => b'p',
        Key::Q => b'q',
        Key::R => b'r',
        Key::S => b's',
        Key::T => b't',
        Key::U => b'u',
        Key::V => b'v',
        Key::W => b'w',
        Key::X => b'x',
        Key::Y => b'y',
        Key::Z => b'z',
        _ => return None,
    })
}

fn punctuation(key: Key) -> Option<(u8, u8)> {
    Some(match key {
        Key::Digit1 => (b'1', b'!'),
        Key::Digit2 => (b'2', b'@'),
        Key::Digit3 => (b'3', b'#'),
        Key::Digit4 => (b'4', b'$'),
        Key::Digit5 => (b'5', b'%'),
        Key::Digit6 => (b'6', b'^'),
        Key::Digit7 => (b'7', b'&'),
        Key::Digit8 => (b'8', b'*'),
        Key::Digit9 => (b'9', b'('),
        Key::Digit0 => (b'0', b')'),
        Key::Minus => (b'-', b'_'),
        Key::Equal => (b'=', b'+'),
        Key::LBracket => (b'[', b'{'),
        Key::RBracket => (b']', b'}'),
        Key::Backslash => (b'\\', b'|'),
        Key::Semicolon => (b';', b':'),
        Key::Quote => (b'\'', b'"'),
        Key::Grave => (b'`', b'~'),
        Key::Comma => (b',', b'<'),
        Key::Dot => (b'.', b'>'),
        Key::Slash => (b'/', b'?'),
        _ => return None,
    })
}
