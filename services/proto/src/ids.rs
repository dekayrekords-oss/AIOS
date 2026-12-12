use core::fmt;

/// Accountable actor (user, agent, service). Kernel-side identity (Phase 13
/// `ao-accounts` will back it).
#[derive(Copy, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AccountId(pub u64);

/// A capability-gated service endpoint, e.g. `serio.com1`, `blk.virtio0`.
#[derive(Copy, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EndpointId(pub u32);

/// Typed operation code drawn from a service's closed `OpTable`.
#[derive(Copy, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct OpCode(pub u16);

/// Monotonic capability grant id, provable in order across audit receipts.
#[derive(Copy, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CapNonce(pub u64);

/// Correlates a request with its response on a channel.
#[derive(Copy, Clone, PartialEq, Eq, Hash)]
pub struct RequestId(pub u32);

impl fmt::Debug for AccountId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AccountId(0x{:x})", self.0)
    }
}
impl fmt::Debug for EndpointId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "EndpointId(0x{:x})", self.0)
    }
}
impl fmt::Debug for OpCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "OpCode({})", self.0)
    }
}
impl fmt::Debug for CapNonce {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CapNonce({})", self.0)
    }
}
impl fmt::Debug for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RequestId({})", self.0)
    }
}

pub const fn op(code: u16) -> OpCode {
    OpCode(code)
}
