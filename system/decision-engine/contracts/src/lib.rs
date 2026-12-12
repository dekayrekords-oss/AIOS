//! Proposed userspace IPC advice envelope, not a capability or kernel integration.
//! No allocation, native pointers, raw struct casts, or executable commands.
#![no_std]
#![forbid(unsafe_code)]

pub mod exec;
pub mod native;

pub const WIRE_LEN: usize = 40;
pub const VERSION: u16 = 1;
pub const ABSTAIN_SLOT: u8 = 255;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Length,
    Version,
    Flags,
    Correlation,
    Expired,
    Deadline,
    Options,
    Selection,
    Score,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Advice {
    pub request_id: [u8; 16],
    pub deadline_ms: u64,
    pub option_count: u8,
    pub selected: Option<u8>,
    /// Conditional option score, NOT calibrated correctness probability.
    pub score_millionths: u32,
    pub margin_millionths: u32,
}

impl Advice {
    pub const fn grants_execution(&self) -> bool {
        false
    }

    /// Correlate to the request retained by the caller, including its original deadline.
    /// The caller must consume the pending request exactly once; this type is not a replay cache.
    pub fn decode(
        wire: &[u8],
        expected_id: [u8; 16],
        expected_deadline: u64,
        expected_options: u8,
        now_ms: u64,
    ) -> Result<Self, Error> {
        if wire.len() != WIRE_LEN {
            return Err(Error::Length);
        }
        if u16::from_le_bytes([wire[0], wire[1]]) != VERSION {
            return Err(Error::Version);
        }
        if wire[3] != 0 || wire[30] != 0 || wire[31] != 0 {
            return Err(Error::Flags);
        }
        let mut request_id = [0; 16];
        request_id.copy_from_slice(&wire[4..20]);
        if request_id != expected_id {
            return Err(Error::Correlation);
        }
        let mut deadline = [0; 8];
        deadline.copy_from_slice(&wire[20..28]);
        let deadline_ms = u64::from_le_bytes(deadline);
        if deadline_ms != expected_deadline {
            return Err(Error::Deadline);
        }
        if now_ms >= deadline_ms {
            return Err(Error::Expired);
        }
        let option_count = wire[28];
        if !(2..=16).contains(&option_count) || option_count != expected_options {
            return Err(Error::Options);
        }
        let selected = match (wire[2], wire[29]) {
            (0, ABSTAIN_SLOT) => None,
            (1, n) if n < option_count => Some(n),
            _ => return Err(Error::Selection),
        };
        let score_millionths = u32::from_le_bytes([wire[32], wire[33], wire[34], wire[35]]);
        let margin_millionths = u32::from_le_bytes([wire[36], wire[37], wire[38], wire[39]]);
        if score_millionths > 1_000_000 || margin_millionths > 1_000_000 {
            return Err(Error::Score);
        }
        Ok(Self {
            request_id,
            deadline_ms,
            option_count,
            selected,
            score_millionths,
            margin_millionths,
        })
    }

    pub fn encode(&self) -> Result<[u8; WIRE_LEN], Error> {
        if !(2..=16).contains(&self.option_count) {
            return Err(Error::Options);
        }
        if self.selected.is_some_and(|n| n >= self.option_count) {
            return Err(Error::Selection);
        }
        if self.score_millionths > 1_000_000 || self.margin_millionths > 1_000_000 {
            return Err(Error::Score);
        }
        let mut wire = [0; WIRE_LEN];
        wire[..2].copy_from_slice(&VERSION.to_le_bytes());
        wire[2] = u8::from(self.selected.is_some());
        wire[4..20].copy_from_slice(&self.request_id);
        wire[20..28].copy_from_slice(&self.deadline_ms.to_le_bytes());
        wire[28] = self.option_count;
        wire[29] = self.selected.unwrap_or(ABSTAIN_SLOT);
        wire[32..36].copy_from_slice(&self.score_millionths.to_le_bytes());
        wire[36..40].copy_from_slice(&self.margin_millionths.to_le_bytes());
        Ok(wire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn example() -> Advice {
        Advice {
            request_id: [7; 16],
            deadline_ms: 1000,
            option_count: 2,
            selected: Some(0),
            score_millionths: 900_000,
            margin_millionths: 800_000,
        }
    }
    #[test]
    fn round_trip_never_grants_execution() {
        let a = example();
        let wire = a.encode().unwrap();
        assert_eq!(Advice::decode(&wire, [7; 16], 1000, 2, 999), Ok(a));
        assert!(!a.grants_execution());
    }
    #[test]
    fn expired_response_rejected() {
        assert_eq!(
            Advice::decode(&example().encode().unwrap(), [7; 16], 1000, 2, 1000),
            Err(Error::Expired)
        );
    }
    #[test]
    fn different_request_rejected() {
        assert_eq!(
            Advice::decode(&example().encode().unwrap(), [8; 16], 1000, 2, 999),
            Err(Error::Correlation)
        );
    }
    #[test]
    fn permission_bit_rejected() {
        let mut wire = example().encode().unwrap();
        wire[3] = 1;
        assert_eq!(
            Advice::decode(&wire, [7; 16], 1000, 2, 999),
            Err(Error::Flags)
        );
    }
    #[test]
    fn abstention_round_trip() {
        let mut a = example();
        a.selected = None;
        assert_eq!(
            Advice::decode(&a.encode().unwrap(), [7; 16], 1000, 2, 900),
            Ok(a)
        );
    }
    #[test]
    fn deadline_cannot_be_extended() {
        assert_eq!(
            Advice::decode(&example().encode().unwrap(), [7; 16], 900, 2, 800),
            Err(Error::Deadline)
        );
    }
}
