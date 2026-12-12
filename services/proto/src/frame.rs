use alloc::vec::Vec;

use crate::ids::{AccountId, CapNonce, EndpointId, OpCode, RequestId};

pub const MAGIC: u32 = u32::from_le_bytes(*b"AIPC");
pub const VERSION: u8 = 1;
pub const HEADER_LEN: usize = 48;
pub const MAX_PAYLOAD: u64 = 1 << 16;

pub mod kind {
    pub const REQUEST: u8 = 0x01;
    pub const RESPONSE: u8 = 0x02;
    pub const RECEIPT: u8 = 0x04;
    pub const ERROR: u8 = 0x08;
}

/// Fixed 48-byte little-endian frame header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    pub version: u8,
    pub kind: u8,
    pub opcode: OpCode,
    pub request_id: RequestId,
    pub dst: EndpointId,
    pub src: EndpointId,
    pub account: AccountId,
    pub nonce: CapNonce,
    pub payload_len: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub header: Header,
    pub payload: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameError {
    Truncated,
    BadMagic,
    BadVersion,
    BadKind,
    LengthMismatch { declared: u64, actual: u64 },
    PayloadTooLarge(u64),
}

impl Frame {
    /// Encode into the wire form (header + payload); the payload length field
    /// is taken from the actual payload, never trusted from the caller.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER_LEN + self.payload.len());
        out.extend_from_slice(&MAGIC.to_le_bytes());
        out.push(self.header.version);
        out.push(self.header.kind);
        out.extend_from_slice(&self.header.opcode.0.to_le_bytes());
        out.extend_from_slice(&self.header.request_id.0.to_le_bytes());
        out.extend_from_slice(&self.header.dst.0.to_le_bytes());
        out.extend_from_slice(&self.header.src.0.to_le_bytes());
        out.extend_from_slice(&self.header.account.0.to_le_bytes());
        out.extend_from_slice(&self.header.nonce.0.to_le_bytes());
        out.extend_from_slice(&(self.payload.len() as u64).to_le_bytes());
        out.extend_from_slice(&[0u8; 4]);
        out.extend_from_slice(&self.payload);
        out
    }

    /// Decode and structurally validate a frame. Rejects wrong magic/version,
    /// malformed kind bits, declared-vs-actual payload mismatch, and payloads
    /// over `MAX_PAYLOAD`.
    pub fn decode(buf: &[u8]) -> Result<Frame, FrameError> {
        if buf.len() < HEADER_LEN {
            return Err(FrameError::Truncated);
        }
        if u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) != MAGIC {
            return Err(FrameError::BadMagic);
        }
        if buf[4] != VERSION {
            return Err(FrameError::BadVersion);
        }
        if buf[5] & !0x0F != 0 {
            return Err(FrameError::BadKind);
        }
        let payload_len = u64::from_le_bytes(buf[36..44].try_into().unwrap());
        if payload_len > MAX_PAYLOAD {
            return Err(FrameError::PayloadTooLarge(payload_len));
        }
        let actual = (buf.len() - HEADER_LEN) as u64;
        if actual != payload_len {
            return Err(FrameError::LengthMismatch {
                declared: payload_len,
                actual,
            });
        }
        Ok(Frame {
            header: Header {
                version: buf[4],
                kind: buf[5],
                opcode: OpCode(u16::from_le_bytes(buf[6..8].try_into().unwrap())),
                request_id: RequestId(u32::from_le_bytes(buf[8..12].try_into().unwrap())),
                dst: EndpointId(u32::from_le_bytes(buf[12..16].try_into().unwrap())),
                src: EndpointId(u32::from_le_bytes(buf[16..20].try_into().unwrap())),
                account: AccountId(u64::from_le_bytes(buf[20..28].try_into().unwrap())),
                nonce: CapNonce(u64::from_le_bytes(buf[28..36].try_into().unwrap())),
                payload_len,
            },
            payload: buf[HEADER_LEN..].to_vec(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{kind, Frame, FrameError, Header, HEADER_LEN, MAX_PAYLOAD, VERSION};
    use crate::ids::{op, AccountId, CapNonce, EndpointId, RequestId};

    fn sample(nonce: u64, payload: &[u8]) -> Frame {
        Frame {
            header: Header {
                version: VERSION,
                kind: kind::REQUEST,
                opcode: op(0x02),
                request_id: RequestId(7),
                dst: EndpointId(2),
                src: EndpointId(1),
                account: AccountId(0xabc),
                nonce: CapNonce(nonce),
                payload_len: payload.len() as u64,
            },
            payload: payload.to_vec(),
        }
    }

    #[test]
    fn roundtrip() {
        let f = sample(41, &[0xde, 0xad, 0xbe, 0xef]);
        let bytes = f.encode();
        assert_eq!(bytes.len(), HEADER_LEN + 4);
        let back = Frame::decode(&bytes).unwrap();
        assert_eq!(back.header, f.header);
        assert_eq!(back.payload, f.payload);
    }

    #[test]
    fn zero_payload_roundtrip() {
        let f = sample(0, &[]);
        let back = Frame::decode(&f.encode()).unwrap();
        assert_eq!(back, f);
    }

    #[test]
    fn rejects_bad_magic_version_kind() {
        let mut bytes = sample(1, b"x").encode();
        bytes[0] = 0x00;
        assert_eq!(Frame::decode(&bytes), Err(FrameError::BadMagic));

        let mut bytes = sample(1, b"x").encode();
        bytes[4] = 99;
        assert_eq!(Frame::decode(&bytes), Err(FrameError::BadVersion));

        let mut bytes = sample(1, b"x").encode();
        bytes[5] = 0x80;
        assert_eq!(Frame::decode(&bytes), Err(FrameError::BadKind));
    }

    #[test]
    fn rejects_length_mismatch_and_truncation() {
        let good = sample(1, b"abcd").encode();
        let mut bad = good.clone();
        bad.truncate(HEADER_LEN + 2); // payload claims 4, actual 2
        assert!(matches!(
            Frame::decode(&bad),
            Err(FrameError::LengthMismatch { .. })
        ));

        assert_eq!(
            Frame::decode(&good[..HEADER_LEN - 1]),
            Err(FrameError::Truncated)
        );
    }

    #[test]
    fn rejects_oversized_payload() {
        let mut bytes = sample(1, &[]).encode();
        bytes[36..44].copy_from_slice(&(MAX_PAYLOAD + 1).to_le_bytes());
        assert_eq!(
            Frame::decode(&bytes),
            Err(FrameError::PayloadTooLarge(MAX_PAYLOAD + 1))
        );
    }
}
