//! Broker-authorized execution, v1: one bounded, reversible operation
//! (`Set` a 32-byte configuration record) behind an authorization check that
//! never consults advice.
//!
//! Authority comes only from: the kernel-authenticated sender being a
//! registered principal whose grant has not been revoked *at execution time*,
//! and a single-use approval, bound to (request id, value digest), delivered
//! by the approver over a separate channel the client cannot reach. The
//! advice fields on a request are recorded for the receipt and ignored by
//! [`Broker::authorize`]: a maximal score cannot turn a denial into an allow.
//!
//! No allocation, no unsafe.

use crate::native::options_digest;

pub const EXEC_VERSION: u16 = 1;
pub const VALUE_LEN: usize = 32;
pub const EXEC_REQ_LEN: usize = 80;
pub const RECEIPT_LEN: usize = 48;
pub const ADMIN_LEN: usize = 40;
pub const MAX_PRINCIPALS: usize = 4;
pub const MAX_APPROVALS: usize = 8;
pub const REPLAY_RING: usize = 16;
pub const NO_ADVICE: u8 = 255;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Op {
    Set = 1,
    Rollback = 2,
}

/// Why an operation was refused. Closed vocabulary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Deny {
    NotPrincipal = 1,
    Revoked = 2,
    NoApproval = 3,
    ApprovalExpired = 4,
    BadValue = 5,
    Replay = 6,
    Expired = 7,
    BadOp = 8,
    Malformed = 9,
    NoReceipt = 10,
}

impl Deny {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            1 => Self::NotPrincipal,
            2 => Self::Revoked,
            3 => Self::NoApproval,
            4 => Self::ApprovalExpired,
            5 => Self::BadValue,
            6 => Self::Replay,
            7 => Self::Expired,
            8 => Self::BadOp,
            9 => Self::Malformed,
            10 => Self::NoReceipt,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Status {
    Done = 0,
    Denied = 1,
    Failed = 2,
    RolledBack = 3,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExecRequest {
    pub op: Op,
    pub request_id: [u8; 16],
    pub deadline_ms: u64,
    pub value: [u8; VALUE_LEN],
    /// Advice that motivated the request. RECORDED ONLY; never authorizes.
    pub advice_slot: u8,
    pub advice_score_millionths: u32,
    /// For `Rollback`: the receipt being undone.
    pub receipt_id: u64,
}

impl ExecRequest {
    pub fn encode(&self) -> [u8; EXEC_REQ_LEN] {
        let mut w = [0u8; EXEC_REQ_LEN];
        w[..2].copy_from_slice(&EXEC_VERSION.to_le_bytes());
        w[2] = self.op as u8;
        w[4..20].copy_from_slice(&self.request_id);
        w[20..28].copy_from_slice(&self.deadline_ms.to_le_bytes());
        w[28..60].copy_from_slice(&self.value);
        w[60] = self.advice_slot;
        w[64..68].copy_from_slice(&self.advice_score_millionths.to_le_bytes());
        w[68..76].copy_from_slice(&self.receipt_id.to_le_bytes());
        w
    }

    pub fn decode(w: &[u8]) -> Result<Self, Deny> {
        if w.len() != EXEC_REQ_LEN {
            return Err(Deny::Malformed);
        }
        if u16::from_le_bytes([w[0], w[1]]) != EXEC_VERSION {
            return Err(Deny::Malformed);
        }
        if w[3] != 0 || w[61..64].iter().any(|b| *b != 0) || w[76..].iter().any(|b| *b != 0) {
            return Err(Deny::Malformed);
        }
        let op = match w[2] {
            1 => Op::Set,
            2 => Op::Rollback,
            _ => return Err(Deny::BadOp),
        };
        let mut request_id = [0u8; 16];
        request_id.copy_from_slice(&w[4..20]);
        let mut d = [0u8; 8];
        d.copy_from_slice(&w[20..28]);
        let mut value = [0u8; VALUE_LEN];
        value.copy_from_slice(&w[28..60]);
        let mut r = [0u8; 8];
        r.copy_from_slice(&w[68..76]);
        Ok(Self {
            op,
            request_id,
            deadline_ms: u64::from_le_bytes(d),
            value,
            advice_slot: w[60],
            advice_score_millionths: u32::from_le_bytes([w[64], w[65], w[66], w[67]]),
            receipt_id: u64::from_le_bytes(r),
        })
    }
}

/// What the broker tells the requester. The digests are FNV-1a
/// ([`options_digest`]) of the 32-byte records, taken from what was *read back
/// from the file*, not from what was intended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Receipt {
    pub status: Status,
    pub reason: u8,
    pub request_id: [u8; 16],
    pub receipt_id: u64,
    pub old_digest: u32,
    pub new_digest: u32,
    pub verified_digest: u32,
}

impl Receipt {
    pub fn denied(request_id: [u8; 16], why: Deny) -> Self {
        Self {
            status: Status::Denied,
            reason: why as u8,
            request_id,
            receipt_id: 0,
            old_digest: 0,
            new_digest: 0,
            verified_digest: 0,
        }
    }

    pub fn encode(&self) -> [u8; RECEIPT_LEN] {
        let mut w = [0u8; RECEIPT_LEN];
        w[..2].copy_from_slice(&EXEC_VERSION.to_le_bytes());
        w[2] = self.status as u8;
        w[3] = self.reason;
        w[4..20].copy_from_slice(&self.request_id);
        w[20..28].copy_from_slice(&self.receipt_id.to_le_bytes());
        w[28..32].copy_from_slice(&self.old_digest.to_le_bytes());
        w[32..36].copy_from_slice(&self.new_digest.to_le_bytes());
        w[36..40].copy_from_slice(&self.verified_digest.to_le_bytes());
        w
    }

    pub fn decode(w: &[u8]) -> Option<Self> {
        if w.len() != RECEIPT_LEN || u16::from_le_bytes([w[0], w[1]]) != EXEC_VERSION {
            return None;
        }
        if w[40..].iter().any(|b| *b != 0) {
            return None;
        }
        let status = match w[2] {
            0 => Status::Done,
            1 => Status::Denied,
            2 => Status::Failed,
            3 => Status::RolledBack,
            _ => return None,
        };
        let mut request_id = [0u8; 16];
        request_id.copy_from_slice(&w[4..20]);
        let mut r = [0u8; 8];
        r.copy_from_slice(&w[20..28]);
        Some(Self {
            status,
            reason: w[3],
            request_id,
            receipt_id: u64::from_le_bytes(r),
            old_digest: u32::from_le_bytes([w[28], w[29], w[30], w[31]]),
            new_digest: u32::from_le_bytes([w[32], w[33], w[34], w[35]]),
            verified_digest: u32::from_le_bytes([w[36], w[37], w[38], w[39]]),
        })
    }
}

/// Approver -> broker, on a channel only the approver holds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Admin {
    /// Approve exactly one request with exactly this value digest until `expires_ms`.
    Approve {
        request_id: [u8; 16],
        value_digest: u32,
        expires_ms: u64,
    },
    /// Withdraw a principal's grant. Takes effect for any not-yet-executed request.
    RevokePrincipal { pid: u64 },
    /// Withdraw one approval.
    RevokeApproval { request_id: [u8; 16] },
}

impl Admin {
    pub fn encode(&self) -> [u8; ADMIN_LEN] {
        let mut w = [0u8; ADMIN_LEN];
        w[..2].copy_from_slice(&EXEC_VERSION.to_le_bytes());
        match self {
            Admin::Approve {
                request_id,
                value_digest,
                expires_ms,
            } => {
                w[2] = 1;
                w[4..20].copy_from_slice(request_id);
                w[20..24].copy_from_slice(&value_digest.to_le_bytes());
                w[24..32].copy_from_slice(&expires_ms.to_le_bytes());
            }
            Admin::RevokePrincipal { pid } => {
                w[2] = 2;
                w[20..28].copy_from_slice(&pid.to_le_bytes());
            }
            Admin::RevokeApproval { request_id } => {
                w[2] = 3;
                w[4..20].copy_from_slice(request_id);
            }
        }
        w
    }

    pub fn decode(w: &[u8]) -> Option<Self> {
        if w.len() != ADMIN_LEN || u16::from_le_bytes([w[0], w[1]]) != EXEC_VERSION || w[3] != 0 {
            return None;
        }
        let mut id = [0u8; 16];
        id.copy_from_slice(&w[4..20]);
        match w[2] {
            1 => {
                let mut e = [0u8; 8];
                e.copy_from_slice(&w[24..32]);
                Some(Admin::Approve {
                    request_id: id,
                    value_digest: u32::from_le_bytes([w[20], w[21], w[22], w[23]]),
                    expires_ms: u64::from_le_bytes(e),
                })
            }
            2 => {
                let mut p = [0u8; 8];
                p.copy_from_slice(&w[20..28]);
                Some(Admin::RevokePrincipal {
                    pid: u64::from_le_bytes(p),
                })
            }
            3 => Some(Admin::RevokeApproval { request_id: id }),
            _ => None,
        }
    }
}

/// A value is acceptable when it is printable ASCII (space..='~'): no NULs,
/// newlines or control bytes ever reach the file.
pub fn value_ok(v: &[u8; VALUE_LEN]) -> bool {
    v.iter().all(|b| (0x20..=0x7e).contains(b))
}

pub fn value_digest(v: &[u8; VALUE_LEN]) -> u32 {
    options_digest(v)
}

#[derive(Clone, Copy)]
struct Principal {
    pid: u64,
    revoked: bool,
    used: bool,
}

#[derive(Clone, Copy)]
struct Approval {
    request_id: [u8; 16],
    value_digest: u32,
    expires_ms: u64,
    used: bool,
}

/// What the executor is cleared to do after a successful [`Broker::authorize`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Plan {
    pub op: Op,
    pub value: [u8; VALUE_LEN],
    pub request_id: [u8; 16],
    pub advice_slot: u8,
}

pub struct Broker {
    approver_pid: u64,
    principals: [Principal; MAX_PRINCIPALS],
    approvals: [Approval; MAX_APPROVALS],
    seen: [[u8; 16]; REPLAY_RING],
    seen_next: usize,
    next_receipt: u64,
    /// The one receipt that can be rolled back: (id, previous record).
    last: Option<(u64, [u8; VALUE_LEN])>,
}

impl Broker {
    pub const fn new(approver_pid: u64) -> Self {
        const P: Principal = Principal {
            pid: 0,
            revoked: false,
            used: false,
        };
        const A: Approval = Approval {
            request_id: [0; 16],
            value_digest: 0,
            expires_ms: 0,
            used: false,
        };
        Self {
            approver_pid,
            principals: [P; MAX_PRINCIPALS],
            approvals: [A; MAX_APPROVALS],
            seen: [[0; 16]; REPLAY_RING],
            seen_next: 0,
            next_receipt: 1,
            last: None,
        }
    }

    pub fn add_principal(&mut self, pid: u64) -> bool {
        for p in self.principals.iter_mut() {
            if !p.used {
                *p = Principal {
                    pid,
                    revoked: false,
                    used: true,
                };
                return true;
            }
        }
        false
    }

    /// Apply an administrative frame. Only the approver's kernel-authenticated
    /// pid is accepted; anything else is ignored and reported `false`.
    pub fn apply_admin(&mut self, sender: u64, a: Admin) -> bool {
        if sender != self.approver_pid {
            return false;
        }
        match a {
            Admin::Approve {
                request_id,
                value_digest,
                expires_ms,
            } => {
                for s in self.approvals.iter_mut() {
                    if !s.used {
                        *s = Approval {
                            request_id,
                            value_digest,
                            expires_ms,
                            used: true,
                        };
                        return true;
                    }
                }
                false
            }
            Admin::RevokePrincipal { pid } => {
                for p in self.principals.iter_mut() {
                    if p.used && p.pid == pid {
                        p.revoked = true;
                    }
                }
                true
            }
            Admin::RevokeApproval { request_id } => {
                for s in self.approvals.iter_mut() {
                    if s.used && s.request_id == request_id {
                        s.used = false;
                    }
                }
                true
            }
        }
    }

    /// Is `pid` still a live principal *right now*? The executor calls this
    /// again immediately before the mutation, so a revoke that lands between
    /// authorization and execution still stops the write.
    pub fn still_authorized(&self, pid: u64) -> bool {
        self.principals
            .iter()
            .any(|p| p.used && p.pid == pid && !p.revoked)
    }

    /// Decide whether `sender` may perform `req` now. Advice is not an input.
    /// On success the matching approval is consumed (exactly once).
    pub fn authorize(&mut self, sender: u64, req: &ExecRequest, now_ms: u64) -> Result<Plan, Deny> {
        let Some(p) = self.principals.iter().find(|p| p.used && p.pid == sender) else {
            return Err(Deny::NotPrincipal);
        };
        if p.revoked {
            return Err(Deny::Revoked);
        }
        if self.seen.contains(&req.request_id) {
            return Err(Deny::Replay);
        }
        if now_ms >= req.deadline_ms {
            return Err(Deny::Expired);
        }
        let digest = match req.op {
            Op::Set => {
                if !value_ok(&req.value) {
                    return Err(Deny::BadValue);
                }
                value_digest(&req.value)
            }
            Op::Rollback => {
                if self.last.map(|(id, _)| id) != Some(req.receipt_id) {
                    return Err(Deny::NoReceipt);
                }
                0
            }
        };
        let Some(slot) = self
            .approvals
            .iter()
            .position(|s| s.used && s.request_id == req.request_id && s.value_digest == digest)
        else {
            return Err(Deny::NoApproval);
        };
        if now_ms >= self.approvals[slot].expires_ms {
            self.approvals[slot].used = false;
            return Err(Deny::ApprovalExpired);
        }
        // Commit: consume the approval and remember the id.
        self.approvals[slot].used = false;
        self.seen[self.seen_next] = req.request_id;
        self.seen_next = (self.seen_next + 1) % REPLAY_RING;
        Ok(Plan {
            op: req.op,
            value: req.value,
            request_id: req.request_id,
            advice_slot: req.advice_slot,
        })
    }

    /// Record a completed `Set` so it can be rolled back; returns its receipt id.
    pub fn record(&mut self, previous: [u8; VALUE_LEN]) -> u64 {
        let id = self.next_receipt;
        self.next_receipt += 1;
        self.last = Some((id, previous));
        id
    }

    /// The record `Rollback` must restore, if `receipt_id` is the live receipt.
    pub fn previous_for(&self, receipt_id: u64) -> Option<[u8; VALUE_LEN]> {
        match self.last {
            Some((id, v)) if id == receipt_id => Some(v),
            _ => None,
        }
    }

    /// Forget the live receipt after it has been rolled back.
    pub fn clear_receipt(&mut self) {
        self.last = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const APPROVER: u64 = 90;
    const CLIENT: u64 = 7;

    fn val(c: u8) -> [u8; VALUE_LEN] {
        [c; VALUE_LEN]
    }
    fn set(id: u8, v: [u8; VALUE_LEN]) -> ExecRequest {
        ExecRequest {
            op: Op::Set,
            request_id: [id; 16],
            deadline_ms: 10_000,
            value: v,
            advice_slot: 0,
            advice_score_millionths: 1_000_000,
            receipt_id: 0,
        }
    }
    fn broker() -> Broker {
        let mut b = Broker::new(APPROVER);
        assert!(b.add_principal(CLIENT));
        b
    }
    fn approve(b: &mut Broker, id: u8, v: [u8; VALUE_LEN], exp: u64) {
        assert!(b.apply_admin(
            APPROVER,
            Admin::Approve {
                request_id: [id; 16],
                value_digest: value_digest(&v),
                expires_ms: exp
            }
        ));
    }

    #[test]
    fn approved_request_is_authorized_once() {
        let mut b = broker();
        approve(&mut b, 1, val(b'a'), 9_000);
        assert!(b.authorize(CLIENT, &set(1, val(b'a')), 1_000).is_ok());
        // Same id again: replay (and the approval is spent).
        assert_eq!(
            b.authorize(CLIENT, &set(1, val(b'a')), 1_001),
            Err(Deny::Replay)
        );
    }
    #[test]
    fn a_maximal_advice_score_never_bypasses_a_denial() {
        let mut b = broker();
        let mut r = set(1, val(b'a'));
        r.advice_score_millionths = 1_000_000;
        r.advice_slot = 0;
        assert_eq!(b.authorize(CLIENT, &r, 1_000), Err(Deny::NoApproval));
    }
    #[test]
    fn unregistered_sender_denied_even_with_an_approval() {
        let mut b = broker();
        approve(&mut b, 1, val(b'a'), 9_000);
        assert_eq!(
            b.authorize(8, &set(1, val(b'a')), 1_000),
            Err(Deny::NotPrincipal)
        );
    }
    #[test]
    fn approval_binds_the_value() {
        let mut b = broker();
        approve(&mut b, 1, val(b'a'), 9_000);
        assert_eq!(
            b.authorize(CLIENT, &set(1, val(b'b')), 1_000),
            Err(Deny::NoApproval)
        );
    }
    #[test]
    fn approval_binds_the_request_id() {
        let mut b = broker();
        approve(&mut b, 1, val(b'a'), 9_000);
        assert_eq!(
            b.authorize(CLIENT, &set(2, val(b'a')), 1_000),
            Err(Deny::NoApproval)
        );
    }
    #[test]
    fn revoking_the_principal_between_approval_and_execution_denies() {
        let mut b = broker();
        approve(&mut b, 1, val(b'a'), 9_000);
        assert!(b.apply_admin(APPROVER, Admin::RevokePrincipal { pid: CLIENT }));
        assert_eq!(
            b.authorize(CLIENT, &set(1, val(b'a')), 1_000),
            Err(Deny::Revoked)
        );
        assert!(!b.still_authorized(CLIENT));
    }
    #[test]
    fn revoke_after_authorize_is_seen_by_the_recheck() {
        let mut b = broker();
        approve(&mut b, 1, val(b'a'), 9_000);
        assert!(b.authorize(CLIENT, &set(1, val(b'a')), 1_000).is_ok());
        assert!(b.apply_admin(APPROVER, Admin::RevokePrincipal { pid: CLIENT }));
        assert!(
            !b.still_authorized(CLIENT),
            "the executor's pre-write recheck must fail"
        );
    }
    #[test]
    fn revoked_approval_and_expired_approval_deny() {
        let mut b = broker();
        approve(&mut b, 1, val(b'a'), 9_000);
        assert!(b.apply_admin(
            APPROVER,
            Admin::RevokeApproval {
                request_id: [1; 16]
            }
        ));
        assert_eq!(
            b.authorize(CLIENT, &set(1, val(b'a')), 1_000),
            Err(Deny::NoApproval)
        );
        approve(&mut b, 2, val(b'a'), 1_500);
        assert_eq!(
            b.authorize(CLIENT, &set(2, val(b'a')), 2_000),
            Err(Deny::ApprovalExpired)
        );
    }
    #[test]
    fn a_recycled_pid_does_not_inherit_the_principal_grant() {
        let mut b = Broker::new(APPROVER);
        let old = 7u64 | (1u64 << 32);
        let recycled = 7u64 | (2u64 << 32);
        assert!(b.add_principal(old));
        approve(&mut b, 1, val(b'a'), 9_000);
        assert_eq!(
            b.authorize(recycled, &set(1, val(b'a')), 1_000),
            Err(Deny::NotPrincipal)
        );
        assert!(b.authorize(old, &set(1, val(b'a')), 1_000).is_ok());
    }
    #[test]
    fn only_the_approver_can_administer() {
        let mut b = broker();
        let a = Admin::Approve {
            request_id: [1; 16],
            value_digest: 0,
            expires_ms: 9_000,
        };
        assert!(
            !b.apply_admin(CLIENT, a),
            "a principal cannot approve itself"
        );
        assert!(!b.apply_admin(8, Admin::RevokePrincipal { pid: CLIENT }));
        assert!(b.still_authorized(CLIENT));
    }
    #[test]
    fn unsafe_values_and_stale_deadlines_denied() {
        let mut b = broker();
        let mut v = val(b'a');
        v[5] = b'\n';
        approve(&mut b, 1, v, 9_000);
        assert_eq!(b.authorize(CLIENT, &set(1, v), 1_000), Err(Deny::BadValue));
        let mut r = set(2, val(b'a'));
        r.deadline_ms = 500;
        approve(&mut b, 2, val(b'a'), 9_000);
        assert_eq!(b.authorize(CLIENT, &r, 1_000), Err(Deny::Expired));
    }
    #[test]
    fn rollback_needs_the_live_receipt_and_its_own_approval() {
        let mut b = broker();
        approve(&mut b, 1, val(b'a'), 9_000);
        assert!(b.authorize(CLIENT, &set(1, val(b'a')), 1_000).is_ok());
        let id = b.record(val(b'0'));
        let mut rb = set(3, val(b' '));
        rb.op = Op::Rollback;
        rb.receipt_id = id + 1;
        assert_eq!(b.authorize(CLIENT, &rb, 1_000), Err(Deny::NoReceipt));
        rb.receipt_id = id;
        assert_eq!(b.authorize(CLIENT, &rb, 1_000), Err(Deny::NoApproval));
        assert!(b.apply_admin(
            APPROVER,
            Admin::Approve {
                request_id: [3; 16],
                value_digest: 0,
                expires_ms: 9_000
            }
        ));
        assert!(b.authorize(CLIENT, &rb, 1_000).is_ok());
        assert_eq!(b.previous_for(id), Some(val(b'0')));
    }
    #[test]
    fn frames_round_trip_and_reject_smuggled_bytes() {
        let r = set(4, val(b'z'));
        assert_eq!(ExecRequest::decode(&r.encode()), Ok(r));
        let mut w = r.encode();
        w[3] = 1;
        assert_eq!(ExecRequest::decode(&w), Err(Deny::Malformed));
        let mut w = r.encode();
        w[79] = 1;
        assert_eq!(ExecRequest::decode(&w), Err(Deny::Malformed));
        let rc = Receipt {
            status: Status::Done,
            reason: 0,
            request_id: [4; 16],
            receipt_id: 9,
            old_digest: 1,
            new_digest: 2,
            verified_digest: 2,
        };
        assert_eq!(Receipt::decode(&rc.encode()), Some(rc));
        let a = Admin::Approve {
            request_id: [5; 16],
            value_digest: 6,
            expires_ms: 7,
        };
        assert_eq!(Admin::decode(&a.encode()), Some(a));
    }
}
