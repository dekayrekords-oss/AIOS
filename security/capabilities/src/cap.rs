use aios_service_proto::ids::{AccountId, CapNonce, EndpointId};

use crate::opset::OpSet;

/// What a grant is allowed to touch. Phase 5 scopes are concrete driver
/// endpoints; whole-class scopes are deliberately not expressible.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Endpoint(EndpointId),
}

impl Scope {
    pub const fn endpoint(self) -> Option<EndpointId> {
        match self {
            Scope::Endpoint(e) => Some(e),
        }
    }
}

/// A single point on the capability axis. `nonce` is monotonic and provable
/// in order; `deadline_ms` bounds the grant (renewal requires approval).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capability {
    pub nonce: CapNonce,
    pub account: AccountId,
    pub scope: Scope,
    pub ops: OpSet,
    pub deadline_ms: Option<u64>,
}
