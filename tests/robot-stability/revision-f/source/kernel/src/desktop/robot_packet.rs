//! Private, opt-in COM3 simulation protocol. The guest can acknowledge a frame
//! or ask for a fresh sample. No packet type carries a command.
// Even a 7250-second window has fewer than 2^21 ticks at 250 Hz.
// Bind the response to a request so that bytes buffered during a long
// scheduling gap cannot be mistaken for the replacement request.
pub const TICK_MASK: u32 = (1 << 21) - 1;
pub const TAG_MASK: u32 = (1 << 11) - 1;
pub const fn token(tick: u32, tag: u32) -> u32 {
    (tick & TICK_MASK) | ((tag & TAG_MASK) << 21)
}
pub const fn parts(word: u32) -> (u32, u32) {
    (word & TICK_MASK, word >> 21)
}
pub const BYTES: usize = 16;
pub const ACK_BYTES: usize = 8;
pub const START: u8 = 0xA6;
pub const CREDIT: u8 = 0xC7;
pub const PAINTED: u8 = 1;
pub const RETRY: u8 = 2;
pub const HOLD: u8 = 1;
pub const VETO: u8 = 2;
pub const THINKING: u8 = 1;
pub const ANSWER: u8 = 2;
pub const CANCELLED: u8 = 3;
pub const STOPPED: u8 = 4;
pub const REPORT: u8 = 5;
pub const EXPIRED: u8 = 6;
pub const OLD: u8 = 7;
pub const MAX_POSITION: u16 = 500;
pub const MAX_SPEED: i16 = 200;
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Frame {
    pub tick: u32,
    pub position: u16,
    pub goal: u16,
    pub speed: i16,
    pub age_ms: u8,
    pub flags: u8,
    pub net_age_ms: u8,
}
pub fn crc(data: &[u8]) -> u16 {
    let mut value = 0xffffu16;
    for byte in data {
        value ^= (*byte as u16) << 8;
        for _ in 0..8 {
            value = if value & 0x8000 != 0 {
                (value << 1) ^ 0x1021
            } else {
                value << 1
            };
        }
    }
    value
}
fn seal<const N: usize>(data: &mut [u8; N]) {
    let check = crc(&data[..N - 2]).to_le_bytes();
    data[N - 2..].copy_from_slice(&check)
}
fn valid(data: &[u8]) -> bool {
    let n = data.len();
    crc(&data[..n - 2]) == u16::from_le_bytes([data[n - 2], data[n - 1]])
}
impl Frame {
    pub fn state(self) -> u8 {
        self.flags >> 2
    }
    pub fn hold(self) -> bool {
        self.flags & HOLD != 0
    }
    fn allowed(&self) -> bool {
        parts(self.tick).0 != 0
            && self.position <= MAX_POSITION
            && self.goal <= MAX_POSITION
            && (-MAX_SPEED..=MAX_SPEED).contains(&self.speed)
            && self.state() <= OLD
            && (!self.hold() || self.speed == 0)
            && (self.hold() || (self.age_ms <= 40 && self.net_age_ms <= 100))
    }
    #[cfg(not(target_os = "uefi"))]
    pub fn packet(self) -> Option<[u8; BYTES]> {
        if !self.allowed() {
            return None;
        }
        let mut data = [0; BYTES];
        data[0] = START;
        data[1..5].copy_from_slice(&self.tick.to_le_bytes());
        data[5..7].copy_from_slice(&self.position.to_le_bytes());
        data[7..9].copy_from_slice(&self.goal.to_le_bytes());
        data[9..11].copy_from_slice(&self.speed.to_le_bytes());
        data[11] = self.age_ms;
        data[12] = self.flags;
        data[13] = self.net_age_ms;
        seal(&mut data);
        Some(data)
    }
    pub fn parse(data: &[u8; BYTES]) -> Option<Self> {
        if data[0] != START || !valid(data) {
            return None;
        }
        let v = Self {
            tick: u32::from_le_bytes(data[1..5].try_into().ok()?),
            position: u16::from_le_bytes([data[5], data[6]]),
            goal: u16::from_le_bytes([data[7], data[8]]),
            speed: i16::from_le_bytes([data[9], data[10]]),
            age_ms: data[11],
            flags: data[12],
            net_age_ms: data[13],
        };
        v.allowed().then_some(v)
    }
}
#[cfg(any(target_os = "uefi", test))]
pub fn ack(tick: u32, painted: bool) -> [u8; ACK_BYTES] {
    let mut data = [0; ACK_BYTES];
    data[0] = CREDIT;
    data[1] = if painted { PAINTED } else { RETRY };
    data[2..6].copy_from_slice(&tick.to_le_bytes());
    seal(&mut data);
    data
}
#[cfg(not(target_os = "uefi"))]
pub fn parse_ack(data: &[u8; ACK_BYTES]) -> Option<(u32, bool)> {
    if data[0] != CREDIT || !matches!(data[1], PAINTED | RETRY) || !valid(data) {
        return None;
    }
    let tick = u32::from_le_bytes(data[2..6].try_into().ok()?);
    let ok = data[1] == PAINTED;
    (!ok || parts(tick).0 != 0).then_some((tick, ok))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_each_bit_flip_and_impossible_state() {
        let f = Frame {
            tick: 32,
            position: 80,
            goal: 410,
            speed: -135,
            age_ms: 2,
            flags: THINKING << 2,
            net_age_ms: 16,
        };
        let raw = f.packet().unwrap();
        assert_eq!(Frame::parse(&raw), Some(f));
        for k in 0..128 {
            let mut b = raw;
            b[k / 8] ^= 1 << (k % 8);
            assert_eq!(Frame::parse(&b), None)
        }
        for (offset, value) in [(12, 32), (12, HOLD), (5, 255), (11, 41), (13, 101)] {
            let mut b = raw;
            b[offset] = value;
            if offset == 5 {
                b[6] = 2
            }
            seal(&mut b);
            assert_eq!(Frame::parse(&b), None)
        }
        assert!(Frame { tick: 0, ..f }.packet().is_none());
        assert!(Frame {
            speed: i16::MIN,
            ..f
        }
        .packet()
        .is_none());
        assert!(Frame {
            flags: HOLD,
            speed: 0,
            age_ms: 255,
            ..f
        }
        .packet()
        .is_some());
        assert_eq!(crc(b"123456789"), 0x29b1);
    }
    #[test]
    fn lease_echo_and_tick_are_independent() {
        for tag in 0..=TAG_MASK {
            for tick in [1, 1_812_500, TICK_MASK] {
                let w = token(tick, tag);
                assert_eq!(parts(w), (tick, tag));
                assert_eq!(parse_ack(&ack(w, true)), Some((w, true)));
            }
            assert_eq!(parse_ack(&ack(token(0, tag), true)), None)
        }
    }
    #[test]
    fn acknowledgements_cannot_echo_as_frames() {
        for (tick, ok) in [(0, false), (1, true), (567, false), (u32::MAX, true)] {
            let v = ack(tick, ok);
            assert_eq!(parse_ack(&v), Some((tick, ok)));
            for k in 0..64 {
                let mut b = v;
                b[k / 8] ^= 1 << (k % 8);
                assert!(parse_ack(&b).is_none())
            }
        }
        assert!(parse_ack(&ack(0, true)).is_none())
    }
}
