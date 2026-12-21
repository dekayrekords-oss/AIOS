//! Separate controller responses and auxiliary-device bytes from scan codes.
//!
//! The i8042 data port is one byte wide and three producers share it: the
//! keyboard, the mouse (status bit 5), and the controller itself answering a
//! command. Nothing in the byte's value distinguishes them. `0x45` is both a
//! Num Lock make and a plausible command byte. `0xFA` is ACK and also not a
//! scan code the decoder should treat as a key. `0xAA` is both BAT-complete
//! and the set-1 break of Left Shift.
//!
//! The driver arms [`Classifier`] for the single next non-auxiliary byte when
//! it has issued a command. Auxiliary bytes do not satisfy that wait.

/// Status bit 0: output buffer full. The driver reads data only when this is set.
pub const STATUS_OBF: u8 = 0x01;
/// Status bit 1: input buffer full. A write before this clears is refused by a timeout.
pub const STATUS_IBF: u8 = 0x02;
/// Status bit 5: the output byte belongs to the auxiliary device (mouse).
pub const STATUS_AUX: u8 = 0x20;
/// Status bit 6: general / receive / transmit timeout error on the i8042 wire.
pub const STATUS_TIMEOUT: u8 = 0x40;
/// Status bit 7: serial parity error on the i8042 wire.
pub const STATUS_PARITY: u8 = 0x80;
/// Status bits indicating the output byte was corrupted by a wire timeout or parity error.
pub const STATUS_ERROR_MASK: u8 = STATUS_TIMEOUT | STATUS_PARITY;

/// Unsolicited PS/2 keyboard protocol replies that pass through i8042 Set-1
/// translation unchanged and never represent a Set-1 make or break scan code:
/// `0xEE` (Echo), `0xFA` (ACK), `0xFC`/`0xFD` (BAT failure), `0xFE` (Resend).
const fn is_unsolicited_protocol(byte: u8) -> bool {
    matches!(byte, 0xEE | 0xFA | 0xFC | 0xFD | 0xFE)
}

/// What the driver is owed from the next keyboard-channel byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Expect {
    Idle,
    Controller,
    Ack,
}

/// One classified data byte. The decoder is only fed [`Class::Scan`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    Scan(u8),
    Aux(u8),
    Controller(u8),
    Ack,
    /// Armed for `0xFA` and got something else. Not a scan code unless the
    /// caller explicitly decides to recover by decoding `data` itself.
    AckMismatch(u8),
    /// Keyboard-channel byte accompanied by controller timeout (`0x40`),
    /// or parity (`0x80`) status error bits.
    StatusError {
        status: u8,
        data: u8,
    },
    /// Unsolicited keyboard protocol reply (`0xEE`, `0xFA`, `0xFC`, `0xFD`,
    /// `0xFE`) received while no command reply was armed.
    Protocol(u8),
}

/// Command/response latch in front of the decoder.
#[derive(Clone, Debug)]
pub struct Classifier {
    expect: Expect,
    aux: u32,
    responses: u32,
    acks: u32,
    mismatches: u32,
    errors: u32,
    protocol: u32,
}

impl Classifier {
    pub const fn new() -> Self {
        Self {
            expect: Expect::Idle,
            aux: 0,
            responses: 0,
            acks: 0,
            mismatches: 0,
            errors: 0,
            protocol: 0,
        }
    }

    /// The next non-auxiliary byte is a controller reply (read of the command byte,
    /// self-test `0x55`, interface test `0x00`, …).
    pub fn arm_controller(&mut self) {
        self.expect = Expect::Controller;
    }

    /// The next non-auxiliary byte should be the keyboard ACK `0xFA`.
    pub fn arm_ack(&mut self) {
        self.expect = Expect::Ack;
    }

    pub fn cancel(&mut self) {
        self.expect = Expect::Idle;
    }

    pub fn aux_dropped(&self) -> u32 {
        self.aux
    }

    pub fn responses(&self) -> u32 {
        self.responses
    }

    pub fn acks(&self) -> u32 {
        self.acks
    }

    pub fn status_errors(&self) -> u32 {
        self.errors
    }

    pub fn protocol_dropped(&self) -> u32 {
        self.protocol
    }

    /// `status` is the status register read that accompanied `data`.
    /// Call this only when [`STATUS_OBF`] was set; a read of data with OBF
    /// clear returns a stale byte on QEMU's i8042.
    pub fn classify(&mut self, status: u8, data: u8) -> Class {
        if status & STATUS_AUX != 0 {
            self.aux = self.aux.saturating_add(1);
            return Class::Aux(data);
        }
        if status & STATUS_ERROR_MASK != 0 {
            self.expect = Expect::Idle;
            self.errors = self.errors.saturating_add(1);
            return Class::StatusError { status, data };
        }
        match self.expect {
            Expect::Controller => {
                self.expect = Expect::Idle;
                self.responses = self.responses.saturating_add(1);
                Class::Controller(data)
            }
            Expect::Ack => {
                self.expect = Expect::Idle;
                if data == 0xFA {
                    self.acks = self.acks.saturating_add(1);
                    Class::Ack
                } else {
                    self.mismatches = self.mismatches.saturating_add(1);
                    Class::AckMismatch(data)
                }
            }
            Expect::Idle => {
                if is_unsolicited_protocol(data) {
                    self.protocol = self.protocol.saturating_add(1);
                    Class::Protocol(data)
                } else {
                    Class::Scan(data)
                }
            }
        }
    }
}

impl Default for Classifier {
    fn default() -> Self {
        Self::new()
    }
}

/// Scan-code bytes the decoder may see. Everything else stays out.
pub fn scan_byte(class: Class) -> Option<u8> {
    match class {
        Class::Scan(byte) => Some(byte),
        Class::Aux(_)
        | Class::Controller(_)
        | Class::Ack
        | Class::AckMismatch(_)
        | Class::StatusError { .. }
        | Class::Protocol(_) => None,
    }
}
