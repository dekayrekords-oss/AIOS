//! Candidate thread ABI. These are register values, not a live trap.
//! The architecture always supplies r9 from the user stack, never this packet.

pub const SPAWN: u64 = 43;
pub const EXIT: u64 = 44;
pub const SELF: u64 = 45;
pub const TLS: u64 = 46;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Call {
    pub number: u64,
    /// rdi, rsi, rdx, r10, r8. The last three are reserved for these calls.
    pub args: [u64; 5],
}

#[repr(C, align(8))]
pub struct Packet([u8; 56]);
const _: () = assert!(core::mem::size_of::<Packet>() == 56);

impl Packet {
    /// The old six logical arguments now occupy a counted byte record.
    pub fn new(entry: u64, argument: u64, stack_bytes: u64, flags: u64,
               control: u64, tls: u64) -> Self {
        let mut bytes = [0; 56];
        bytes[0..2].copy_from_slice(&1u16.to_le_bytes());
        bytes[2..4].copy_from_slice(&56u16.to_le_bytes());
        let values = [entry, argument, stack_bytes, flags, control, tls];
        for (to, value) in bytes[8..].chunks_exact_mut(8).zip(values) {
            to.copy_from_slice(&value.to_le_bytes());
        }
        Self(bytes)
    }

    pub fn bytes(&self) -> &[u8; 56] { &self.0 }

    /// Caller must keep the packet stable at this address until copied.
    pub const fn at(&self, user_address: u64) -> Call {
        Call { number: SPAWN, args: [user_address, 56, 0, 0, 0] }
    }
}

pub const fn exit(code: i64) -> Call {
    Call { number: EXIT, args: [code as u64, 0, 0, 0, 0] }
}
pub const fn current() -> Call { Call { number: SELF, args: [0; 5] } }
pub const fn set_tls(base: u64) -> Call {
    Call { number: TLS, args: [base, 0, 0, 0, 0] }
}
