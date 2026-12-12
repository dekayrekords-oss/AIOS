//! Key identity, separate from scan-code bytes and from text.

/// What a physical key did.
///
/// Typematic repeat is a second make with no intervening break. It is not a
/// second [`Action::Press`]: a consumer that inserts on every `Press` would
/// double-insert if the decoder reported typematic that way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Press,
    Repeat,
    Release,
}

/// Modifier state *after* the event is applied.
///
/// `shift`, `ctrl`, and `alt` are level: true while the corresponding key is
/// down. `caps_lock` is a toggle, changed only by a [`Action::Press`] of
/// [`Key::CapsLock`] — not by repeat and not by release.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Modifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub caps_lock: bool,
}

/// A key the set-1 decoder knows by name.
///
/// Unidentified make codes use [`Key::Unknown`]. Those are not typematic-tracked:
/// each make is a `Press`, and a break without a tracked press is dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Key {
    Esc = 0,
    Digit1,
    Digit2,
    Digit3,
    Digit4,
    Digit5,
    Digit6,
    Digit7,
    Digit8,
    Digit9,
    Digit0,
    Minus,
    Equal,
    Backspace,
    Tab,
    Q,
    W,
    E,
    R,
    T,
    Y,
    U,
    I,
    O,
    P,
    LBracket,
    RBracket,
    Enter,
    LCtrl,
    A,
    S,
    D,
    F,
    G,
    H,
    J,
    K,
    L,
    Semicolon,
    Quote,
    Grave,
    LShift,
    Backslash,
    Z,
    X,
    C,
    V,
    B,
    N,
    M,
    Comma,
    Dot,
    Slash,
    RShift,
    KpStar,
    LAlt,
    Space,
    CapsLock,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    NumLock,
    ScrollLock,
    Kp7,
    Kp8,
    Kp9,
    KpMinus,
    Kp4,
    Kp5,
    Kp6,
    KpPlus,
    Kp1,
    Kp2,
    Kp3,
    Kp0,
    KpDot,
    KpEnter,
    RCtrl,
    KpSlash,
    RAlt,
    Home,
    Up,
    PgUp,
    Left,
    Right,
    End,
    Down,
    PgDn,
    Insert,
    Delete,
    Pause,
    PrintScreen,
    Unknown,
}

impl Key {
    pub(crate) fn slot(self) -> usize {
        self as u8 as usize
    }
}

/// One decoded key transition.
///
/// `make` is the set-1 make code (break bit cleared). `extended` is true when
/// the byte was prefixed with `0xE0`. Text is not stored here; see
/// [`crate::translate`] and [`crate::shell_byte`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyEvent {
    pub key: Key,
    pub action: Action,
    pub mods: Modifiers,
    pub extended: bool,
    pub make: u8,
}
