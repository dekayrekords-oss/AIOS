use alloc::vec::Vec;

use crate::ids::{CapNonce, OpCode, RequestId};

/// Typed request: an op drawn from the service's `OpTable`, an opaque payload,
/// and the grant that authorizes it.
#[derive(Clone, Debug)]
pub struct Request {
    pub op: OpCode,
    pub payload: Vec<u8>,
    pub nonce: CapNonce,
    pub request_id: RequestId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Ok,
    Err,
}

/// Typed reply: a status plus an opaque payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    pub status: Status,
    pub payload: Vec<u8>,
}

impl Reply {
    pub fn ok(payload: Vec<u8>) -> Reply {
        Reply {
            status: Status::Ok,
            payload,
        }
    }

    pub fn err(payload: Vec<u8>) -> Reply {
        Reply {
            status: Status::Err,
            payload,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Reply, Status};

    #[test]
    fn helpers_build_statused_payloads() {
        assert_eq!(Reply::ok(vec![1]).status, Status::Ok);
        assert_eq!(Reply::err(vec![2]).status, Status::Err);
    }
}
