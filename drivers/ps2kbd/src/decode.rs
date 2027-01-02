//! Scan code set 1 (XT) decoder.
//!
//! Bytes in are controller-classified keyboard scan codes. Bytes out are
//! [`KeyEvent`]s. This module does not read ports, translate to characters,
//! or know which layout the shell wants.
//!
//! # Set 1, not set 2
//!
//! QEMU 10.0.12's i8042 (`hw/input/pckbd.c`) resets with translation **off**
//! (`mode = KBD_INT | MOUSE_INT`, bit 6 clear). The keyboard device itself
//! speaks set 2. Guest-visible bytes become set 1 only when command-byte bit 6
//! (`KBD_MODE_KCC`) is set, which calls `ps2_keyboard_set_translation`.
//! The kernel driver sets that bit and reads it back before any byte is
//! decoded. A `0xF0` set-2 break prefix is not understood here: with
//! translation off the driver refuses the device instead of guessing.
//!
//! # Sequences
//!
//! * A pending `0xE0` applies only to the next byte.
//! * `0xE0 0x2A` and `0xE0 0xAA` are the Print Screen fake-shift and are
//!   swallowed. They must not touch [`Key::LShift`], or Print Screen sticks Shift.
//! * `0xE0 0x37` / `0xE0 0xB7` are Print Screen press / release.
//! * Pause is `E1 1D 45 E1 9D C5`. The whole sequence is consumed. It is one
//!   [`Action::Press`] of [`Key::Pause`] and does not leave Ctrl down (`0x1D`
//!   never reaches the normal Ctrl path).
//! * `0x00` and `0xFF` clear a pending prefix and change nothing else.
//! * A prefix still pending when the byte stream pauses stays pending. That is
//!   truncated input, not a key. [`Decoder::resync`] drops it without inventing
//!   a release and without clearing modifiers.

use crate::key::{Action, Key, KeyEvent, Modifiers};

const DOWN_SLOTS: usize = 128;
const PAUSE_TAIL: [u8; 5] = [0x1D, 0x45, 0xE1, 0x9D, 0xC5];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Prefix {
    None,
    E0,
    /// Bytes of [`PAUSE_TAIL`] already matched.
    E1 {
        got: u8,
    },
}

const fn is_non_scan_byte(byte: u8) -> bool {
    matches!(byte, 0x00 | 0xEE | 0xFA | 0xFC | 0xFD | 0xFE | 0xFF)
}

/// Set-1 state machine.
#[derive(Clone, Debug)]
pub struct Decoder {
    down: [bool; DOWN_SLOTS],
    caps: bool,
    prefix: Prefix,
    malformed: u32,
    spurious: u32,
    prefix_restarts: u32,
}

impl Decoder {
    pub const fn new() -> Self {
        Self {
            down: [false; DOWN_SLOTS],
            caps: false,
            prefix: Prefix::None,
            malformed: 0,
            spurious: 0,
            prefix_restarts: 0,
        }
    }

    /// Drop a truncated `E0`/`E1` prefix.
    ///
    /// Does not release keys and does not change modifiers. Used when the
    /// caller gives up on a byte that never arrived.
    pub fn resync(&mut self) {
        self.prefix = Prefix::None;
    }

    pub fn pending_prefix(&self) -> bool {
        !matches!(self.prefix, Prefix::None)
    }

    pub fn work_released(&self) -> bool {
        !self.pending_prefix() && !self.down.iter().any(|p| *p)
    }

    pub fn malformed(&self) -> u32 {
        self.malformed
    }

    /// Breaks that did not match a key this decoder had marked down.
    pub fn spurious_releases(&self) -> u32 {
        self.spurious
    }

    pub fn prefix_restarts(&self) -> u32 {
        self.prefix_restarts
    }

    pub fn is_down(&self, key: Key) -> bool {
        key != Key::Unknown && self.down[key.slot()]
    }

    pub fn caps_lock(&self) -> bool {
        self.caps
    }

    pub fn mods(&self) -> Modifiers {
        Modifiers {
            shift: self.is_down(Key::LShift) || self.is_down(Key::RShift),
            ctrl: self.is_down(Key::LCtrl) || self.is_down(Key::RCtrl),
            alt: self.is_down(Key::LAlt) || self.is_down(Key::RAlt),
            caps_lock: self.caps,
        }
    }

    /// Feed one scan-code byte. At most one event comes back.
    pub fn push(&mut self, byte: u8) -> Option<KeyEvent> {
        self.push_depth(byte, 0)
    }

    fn push_depth(&mut self, byte: u8, depth: u8) -> Option<KeyEvent> {
        // A mismatched Pause byte is reprocessed once. Bound the chain so a
        // hostile stream cannot recurse.
        if depth > 2 {
            self.bump_malformed();
            self.prefix = Prefix::None;
            return None;
        }
        if is_non_scan_byte(byte) {
            self.prefix = Prefix::None;
            self.bump_malformed();
            return None;
        }
        match self.prefix {
            Prefix::E1 { got } => return self.push_pause(byte, got, depth),
            Prefix::E0 => {
                self.prefix = Prefix::None;
                if byte == 0xE0 {
                    self.prefix_restarts = self.prefix_restarts.saturating_add(1);
                    self.prefix = Prefix::E0;
                    return None;
                }
                if byte == 0xE1 {
                    self.prefix_restarts = self.prefix_restarts.saturating_add(1);
                    self.prefix = Prefix::E1 { got: 0 };
                    return None;
                }
                let make = byte & 0x7F;
                // Print Screen's fake shift. Not Left Shift.
                if make == 0x2A {
                    return None;
                }
                return self.emit(true, make, byte & 0x80 != 0);
            }
            Prefix::None => {}
        }
        if byte == 0xE0 {
            self.prefix = Prefix::E0;
            return None;
        }
        if byte == 0xE1 {
            self.prefix = Prefix::E1 { got: 0 };
            return None;
        }
        self.emit(false, byte & 0x7F, byte & 0x80 != 0)
    }

    fn push_pause(&mut self, byte: u8, got: u8, depth: u8) -> Option<KeyEvent> {
        let index = got as usize;
        if index < PAUSE_TAIL.len() && byte == PAUSE_TAIL[index] {
            let next = got + 1;
            if next as usize == PAUSE_TAIL.len() {
                self.prefix = Prefix::None;
                // The sequence already contains the break. One Press, not held.
                return Some(self.event(Key::Pause, true, Action::Press, 0));
            }
            self.prefix = Prefix::E1 { got: next };
            return None;
        }
        self.bump_malformed();
        self.prefix = Prefix::None;
        self.push_depth(byte, depth + 1)
    }

    fn emit(&mut self, extended: bool, make: u8, release: bool) -> Option<KeyEvent> {
        let key = identify(extended, make);
        if release {
            if key == Key::Unknown || !self.down[key.slot()] {
                self.spurious = self.spurious.saturating_add(1);
                return None;
            }
            self.down[key.slot()] = false;
            return Some(self.event(key, extended, Action::Release, make));
        }
        if key != Key::Unknown && self.down[key.slot()] {
            return Some(self.event(key, extended, Action::Repeat, make));
        }
        if key != Key::Unknown {
            self.down[key.slot()] = true;
            if key == Key::CapsLock {
                self.caps = !self.caps;
            }
        }
        Some(self.event(key, extended, Action::Press, make))
    }

    fn event(&self, key: Key, extended: bool, action: Action, make: u8) -> KeyEvent {
        KeyEvent {
            key,
            action,
            mods: self.mods(),
            extended,
            make,
        }
    }

    fn bump_malformed(&mut self) {
        self.malformed = self.malformed.saturating_add(1);
    }
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

/// Map a set-1 make code to a key. `None` is not used; unknown codes are
/// [`Key::Unknown`] so the caller can see that a byte was real and unsupported.
pub fn identify(extended: bool, make: u8) -> Key {
    if extended {
        return match make {
            0x1C => Key::KpEnter,
            0x1D => Key::RCtrl,
            0x35 => Key::KpSlash,
            0x38 => Key::RAlt,
            0x47 => Key::Home,
            0x48 => Key::Up,
            0x49 => Key::PgUp,
            0x4B => Key::Left,
            0x4D => Key::Right,
            0x4F => Key::End,
            0x50 => Key::Down,
            0x51 => Key::PgDn,
            0x52 => Key::Insert,
            0x53 => Key::Delete,
            0x37 => Key::PrintScreen,
            _ => Key::Unknown,
        };
    }
    match make {
        0x01 => Key::Esc,
        0x02 => Key::Digit1,
        0x03 => Key::Digit2,
        0x04 => Key::Digit3,
        0x05 => Key::Digit4,
        0x06 => Key::Digit5,
        0x07 => Key::Digit6,
        0x08 => Key::Digit7,
        0x09 => Key::Digit8,
        0x0A => Key::Digit9,
        0x0B => Key::Digit0,
        0x0C => Key::Minus,
        0x0D => Key::Equal,
        0x0E => Key::Backspace,
        0x0F => Key::Tab,
        0x10 => Key::Q,
        0x11 => Key::W,
        0x12 => Key::E,
        0x13 => Key::R,
        0x14 => Key::T,
        0x15 => Key::Y,
        0x16 => Key::U,
        0x17 => Key::I,
        0x18 => Key::O,
        0x19 => Key::P,
        0x1A => Key::LBracket,
        0x1B => Key::RBracket,
        0x1C => Key::Enter,
        0x1D => Key::LCtrl,
        0x1E => Key::A,
        0x1F => Key::S,
        0x20 => Key::D,
        0x21 => Key::F,
        0x22 => Key::G,
        0x23 => Key::H,
        0x24 => Key::J,
        0x25 => Key::K,
        0x26 => Key::L,
        0x27 => Key::Semicolon,
        0x28 => Key::Quote,
        0x29 => Key::Grave,
        0x2A => Key::LShift,
        0x2B => Key::Backslash,
        0x2C => Key::Z,
        0x2D => Key::X,
        0x2E => Key::C,
        0x2F => Key::V,
        0x30 => Key::B,
        0x31 => Key::N,
        0x32 => Key::M,
        0x33 => Key::Comma,
        0x34 => Key::Dot,
        0x35 => Key::Slash,
        0x36 => Key::RShift,
        0x37 => Key::KpStar,
        0x38 => Key::LAlt,
        0x39 => Key::Space,
        0x3A => Key::CapsLock,
        0x3B => Key::F1,
        0x3C => Key::F2,
        0x3D => Key::F3,
        0x3E => Key::F4,
        0x3F => Key::F5,
        0x40 => Key::F6,
        0x41 => Key::F7,
        0x42 => Key::F8,
        0x43 => Key::F9,
        0x44 => Key::F10,
        0x45 => Key::NumLock,
        0x46 => Key::ScrollLock,
        0x47 => Key::Kp7,
        0x48 => Key::Kp8,
        0x49 => Key::Kp9,
        0x4A => Key::KpMinus,
        0x4B => Key::Kp4,
        0x4C => Key::Kp5,
        0x4D => Key::Kp6,
        0x4E => Key::KpPlus,
        0x4F => Key::Kp1,
        0x50 => Key::Kp2,
        0x51 => Key::Kp3,
        0x52 => Key::Kp0,
        0x53 => Key::KpDot,
        0x57 => Key::F11,
        0x58 => Key::F12,
        _ => Key::Unknown,
    }
}
