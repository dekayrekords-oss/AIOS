use alloc::boxed::Box;
use alloc::vec::Vec;

use crate::catalog::ServiceDesc;
use crate::dispatch::{Dispatch, ServiceContext};
use crate::envelope::{Reply, Request};
use crate::ids::{AccountId, EndpointId, OpCode};

/// The capability boundary: admits (or denies) one op before it can reach a
/// handler. Implemented by `GrantTable`-based gates in `aios-capability`;
/// `AllowAll`/`DenyAll` exist for tests and skeleton wiring.
pub trait CapabilityGate {
    fn authorize(
        &self,
        account: AccountId,
        endpoint: EndpointId,
        op: OpCode,
    ) -> Result<(), CapDenied>;
}

/// The "access denied" unit returned by a `CapabilityGate`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CapDenied;

/// Always admits; test/skeleton gate.
pub struct AllowAll;
impl CapabilityGate for AllowAll {
    fn authorize(&self, _: AccountId, _: EndpointId, _: OpCode) -> Result<(), CapDenied> {
        Ok(())
    }
}

/// Always denies; test/skeleton gate.
pub struct DenyAll;
impl CapabilityGate for DenyAll {
    fn authorize(&self, _: AccountId, _: EndpointId, _: OpCode) -> Result<(), CapDenied> {
        Err(CapDenied)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegistryError {
    DuplicateEndpoint(EndpointId),
    UnknownEndpoint,
    UnknownOp { endpoint: EndpointId, op: OpCode },
    Denied(AccountId, EndpointId, OpCode),
}

/// Kernel-managed registry of capability-gated driver services.
pub struct ServiceRegistry<G: CapabilityGate> {
    gate: G,
    entries: Vec<Entry>,
}

struct Entry {
    desc: ServiceDesc,
    handler: Box<dyn Dispatch>,
}

impl<G: CapabilityGate> ServiceRegistry<G> {
    pub fn new(gate: G) -> Self {
        Self {
            gate,
            entries: Vec::new(),
        }
    }

    pub fn register(
        &mut self,
        desc: ServiceDesc,
        handler: Box<dyn Dispatch>,
    ) -> Result<(), RegistryError> {
        if self
            .entries
            .iter()
            .any(|e| e.desc.endpoint == desc.endpoint)
        {
            return Err(RegistryError::DuplicateEndpoint(desc.endpoint));
        }
        self.entries.push(Entry { desc, handler });
        Ok(())
    }

    pub fn contains(&self, endpoint: EndpointId) -> bool {
        self.entries.iter().any(|e| e.desc.endpoint == endpoint)
    }

    pub fn endpoints(&self) -> impl Iterator<Item = EndpointId> + '_ {
        self.entries.iter().map(|e| e.desc.endpoint)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Dispatch one typed request. Every path runs the capability gate —
    /// the op is admitted or the request is refused before the handler sees
    /// it. Ops not declared by the endpoint are rejected before the gate.
    pub fn dispatch(
        &mut self,
        endpoint: EndpointId,
        ctx: &ServiceContext,
        req: &Request,
    ) -> Result<Reply, RegistryError> {
        let idx = self
            .entries
            .iter()
            .position(|e| e.desc.endpoint == endpoint)
            .ok_or(RegistryError::UnknownEndpoint)?;
        if self.entries[idx].desc.ops.get(req.op).is_none() {
            return Err(RegistryError::UnknownOp {
                endpoint,
                op: req.op,
            });
        }
        self.gate
            .authorize(ctx.account, endpoint, req.op)
            .map_err(|_| RegistryError::Denied(ctx.account, endpoint, req.op))?;
        let entry = &mut self.entries[idx];
        Ok(entry.handler.handle(ctx, req))
    }
}

#[cfg(test)]
mod tests {
    use super::{AllowAll, DenyAll, RegistryError, ServiceRegistry};
    use crate::catalog::{mint_driver_services, ServiceDesc};
    use crate::dispatch::{Dispatch, ServiceContext};
    use crate::envelope::{Reply, Request, Status};
    use crate::ids::{op, AccountId, CapNonce, EndpointId, OpCode, RequestId};
    use alloc::boxed::Box;

    struct Echo;
    impl Dispatch for Echo {
        fn handle(&mut self, _: &ServiceContext, req: &Request) -> Reply {
            Reply::ok(req.payload.clone())
        }
    }

    fn service(endpoint: EndpointId) -> ServiceDesc {
        mint_driver_services()
            .into_iter()
            .find(|d| d.endpoint == endpoint)
            .expect("minted service")
    }

    fn ctx(account: AccountId) -> ServiceContext {
        ServiceContext {
            account,
            endpoint: EndpointId(1),
            request_id: RequestId(1),
            nonce: CapNonce(1),
        }
    }

    #[test]
    fn register_minted_services() {
        let mut reg = ServiceRegistry::new(AllowAll);
        for d in mint_driver_services() {
            reg.register(d, Box::new(Echo)).unwrap();
        }
        assert_eq!(reg.len(), 4);
        assert!(reg.contains(EndpointId(1)));
    }

    #[test]
    fn duplicate_endpoint_rejected() {
        let mut reg = ServiceRegistry::new(AllowAll);
        let d = service(EndpointId(1));
        reg.register(d.clone(), Box::new(Echo)).unwrap();
        assert_eq!(
            reg.register(d, Box::new(Echo)),
            Err(RegistryError::DuplicateEndpoint(EndpointId(1)))
        );
    }

    #[test]
    fn allow_gate_dispatch_ok() {
        let mut reg = ServiceRegistry::new(AllowAll);
        reg.register(service(EndpointId(1)), Box::new(Echo))
            .unwrap();
        let ctx = ctx(AccountId(0xabc));
        let req = Request {
            op: op(2),
            payload: b"hi".to_vec(),
            nonce: CapNonce(9),
            request_id: RequestId(1),
        };
        let reply = reg.dispatch(ctx.endpoint, &ctx, &req).unwrap();
        assert_eq!(reply.status, Status::Ok);
        assert_eq!(reply.payload, b"hi");
    }

    #[test]
    fn deny_gate_refuses() {
        let mut reg = ServiceRegistry::new(DenyAll);
        reg.register(service(EndpointId(1)), Box::new(Echo))
            .unwrap();
        let ctx = ctx(AccountId(0xabc));
        let req = Request {
            op: op(2),
            payload: Vec::new(),
            nonce: CapNonce(9),
            request_id: RequestId(1),
        };
        assert_eq!(
            reg.dispatch(ctx.endpoint, &ctx, &req),
            Err(RegistryError::Denied(
                AccountId(0xabc),
                EndpointId(1),
                OpCode(2)
            ))
        );
    }

    #[test]
    fn unknown_op_and_endpoint_rejected() {
        let mut reg = ServiceRegistry::new(AllowAll);
        reg.register(service(EndpointId(1)), Box::new(Echo))
            .unwrap();
        let ctx = ctx(AccountId(1));
        let bogus = Request {
            op: op(0xf0),
            payload: Vec::new(),
            nonce: CapNonce(1),
            request_id: RequestId(1),
        };
        assert_eq!(
            reg.dispatch(ctx.endpoint, &ctx, &bogus),
            Err(RegistryError::UnknownOp {
                endpoint: EndpointId(1),
                op: OpCode(0xf0)
            })
        );
        let req = Request {
            op: op(2),
            payload: Vec::new(),
            nonce: CapNonce(1),
            request_id: RequestId(1),
        };
        assert_eq!(
            reg.dispatch(EndpointId(99), &ctx, &req),
            Err(RegistryError::UnknownEndpoint)
        );
    }
}
