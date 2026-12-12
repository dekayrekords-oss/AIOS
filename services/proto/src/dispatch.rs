use crate::envelope::{Reply, Request};
use crate::ids::{AccountId, CapNonce, EndpointId, RequestId};

/// Per-call context handed to a handler by the registry: who asked, on which
/// endpoint, with which grant, correlating to a request id.
#[derive(Clone, Copy, Debug)]
pub struct ServiceContext {
    pub account: AccountId,
    pub endpoint: EndpointId,
    pub request_id: RequestId,
    pub nonce: CapNonce,
}

/// A service's operation handler. Implemented by driver services (serial,
/// virtio-blk, virtio-net, ...) and invoked only after the registry's
/// `CapabilityGate` admits the (account, endpoint, op) triple.
pub trait Dispatch {
    fn handle(&mut self, ctx: &ServiceContext, req: &Request) -> Reply;
}
