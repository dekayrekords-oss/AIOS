//! Standard three-byte PS/2 mouse packets.
//!
//! The first byte carries button/sign/overflow flags and always has bit 3 set.
//! Bytes that arrive while the decoder is looking for that sync bit are dropped
//! until a possible packet start arrives. A packet with either overflow bit set
//! is discarded: its displacement is not a valid standard three-byte report.

/// A PS/2 button tracked by the desktop input contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

impl MouseButton {
    pub const ALL: [MouseButton; 3] = [MouseButton::Left, MouseButton::Right, MouseButton::Middle];

    /// The button's bit in a PS/2 packet and in the WM's `buttons` argument.
    pub const fn mask(self) -> u8 {
        match self {
            MouseButton::Left => 1 << 0,
            MouseButton::Right => 1 << 1,
            MouseButton::Middle => 1 << 2,
        }
    }
}

/// One complete, non-overflowing mouse packet.
///
/// `dx` and `dy` use screen coordinates: right and down are positive. PS/2's
/// Y axis has the opposite sign, so the decoder negates it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MousePacket {
    pub dx: i32,
    pub dy: i32,
    pub buttons: u8,
}

/// Streaming decoder for standard three-byte PS/2 mouse packets.
#[derive(Clone, Debug)]
pub struct MouseDecoder {
    bytes: [u8; 3],
    len: usize,
    packets: u32,
    resync_dropped: u32,
    overflow_dropped: u32,
}

impl MouseDecoder {
    pub const fn new() -> Self {
        Self {
            bytes: [0; 3],
            len: 0,
            packets: 0,
            resync_dropped: 0,
            overflow_dropped: 0,
        }
    }

    /// Consume one aux byte. Returns a packet only after all three bytes have
    /// arrived and both overflow flags are clear.
    pub fn push(&mut self, byte: u8) -> Option<MousePacket> {
        if self.len == 0 {
            if byte & (1 << 3) == 0 {
                self.resync_dropped = self.resync_dropped.saturating_add(1);
                return None;
            }
            self.bytes[0] = byte;
            self.len = 1;
            return None;
        }
        self.bytes[self.len] = byte;
        self.len += 1;
        if self.len != 3 {
            return None;
        }

        self.len = 0;
        let flags = self.bytes[0];
        if flags & 0b1100_0000 != 0 {
            self.overflow_dropped = self.overflow_dropped.saturating_add(1);
            return None;
        }

        // The sign flags are the ninth bit of each displacement. Use them
        // explicitly rather than assuming a malformed packet kept them in
        // sync with bit 7 of the low byte.
        let x = self.bytes[1] as i32;
        let y = self.bytes[2] as i32;
        let dx = if flags & (1 << 4) != 0 { x - 256 } else { x };
        let ps2_dy = if flags & (1 << 5) != 0 { y - 256 } else { y };
        let dy = -ps2_dy;
        self.packets = self.packets.saturating_add(1);
        Some(MousePacket {
            dx,
            dy,
            buttons: flags & 0b111,
        })
    }

    /// Discard a partial packet after the transport reports a lost aux byte.
    /// The next byte with bit 3 set starts a new packet.
    pub fn resync(&mut self) {
        self.len = 0;
    }

    pub fn packets(&self) -> u32 {
        self.packets
    }

    pub fn resync_dropped(&self) -> u32 {
        self.resync_dropped
    }

    pub fn overflow_dropped(&self) -> u32 {
        self.overflow_dropped
    }
}

impl Default for MouseDecoder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(decoder: &mut MouseDecoder, bytes: [u8; 3]) -> Option<MousePacket> {
        assert_eq!(decoder.push(bytes[0]), None);
        assert_eq!(decoder.push(bytes[1]), None);
        decoder.push(bytes[2])
    }

    #[test]
    fn decodes_motion_buttons_and_screen_y() {
        let mut d = MouseDecoder::new();
        assert_eq!(
            packet(&mut d, [0b0010_1001, 0x7f, 0xff]),
            Some(MousePacket {
                dx: 127,
                dy: 1,
                buttons: 1,
            })
        );
        assert_eq!(
            packet(&mut d, [0b0011_1110, 0x80, 0x80]),
            Some(MousePacket {
                dx: -128,
                dy: 128,
                buttons: 6,
            })
        );
        assert_eq!(
            packet(&mut d, [0x08, 0xff, 0x00]),
            Some(MousePacket {
                dx: 255,
                dy: 0,
                buttons: 0,
            })
        );
        assert_eq!(d.packets(), 3);
    }

    #[test]
    fn waits_for_sync_without_decoding_partial_packets() {
        let mut d = MouseDecoder::new();
        for byte in [0x00, 0x01, 0x02, 0x07] {
            assert_eq!(d.push(byte), None);
        }
        assert_eq!(d.resync_dropped(), 4);
        assert_eq!(packet(&mut d, [0x08, 3, 4]).unwrap().dx, 3);
        assert_eq!(d.resync_dropped(), 4);
    }

    #[test]
    fn drops_either_overflow_and_resynchronizes_on_the_next_packet() {
        let mut d = MouseDecoder::new();
        assert_eq!(packet(&mut d, [0x48, 0x12, 0x34]), None);
        assert_eq!(packet(&mut d, [0x88, 0x12, 0x34]), None);
        assert_eq!(d.overflow_dropped(), 2);
        assert_eq!(
            packet(&mut d, [0x08, 0x12, 0x34]),
            Some(MousePacket {
                dx: 18,
                dy: -52,
                buttons: 0,
            })
        );
    }

    #[test]
    fn a_valid_header_ending_in_zero_still_decodes() {
        let mut d = MouseDecoder::new();
        assert_eq!(
            packet(&mut d, [0x08, 0, 0]),
            Some(MousePacket {
                dx: 0,
                dy: 0,
                buttons: 0,
            })
        );
    }

    #[test]
    fn dropped_mid_packet_byte_resynchronizes_without_a_shifted_packet() {
        let mut d = MouseDecoder::new();
        assert_eq!(d.push(0x09), None);
        assert_eq!(d.push(0x11), None);
        // The transport drops the first packet's final byte (0x22). Its
        // resync marker must take effect before the next queued byte.
        d.resync();
        assert_eq!(d.push(0x08), None);
        assert_eq!(d.push(0x33), None);
        assert_eq!(
            d.push(0x44),
            Some(MousePacket {
                dx: 0x33,
                dy: -0x44,
                buttons: 0,
            })
        );
        assert_eq!(d.packets(), 1);
    }
}
