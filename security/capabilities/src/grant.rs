use alloc::vec::Vec;

use aios_service_proto::ids::{AccountId, CapNonce, EndpointId, OpCode};
use aios_service_proto::registry::{CapDenied, CapabilityGate};

use crate::cap::{Capability, Scope};
use crate::opset::OpSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GrantError {
    /// No capability exists for this account at all.
    NoGrant,
    /// The account has capabilities, but none scoped to this endpoint.
    ScopeMismatch,
    /// In scope, but the operand op was not granted.
    ActionDenied,
    /// The matching grant's deadline has passed.
    Expired,
}

/// The capability DB's enforcement table. The kernel re-queries a fresh check
/// per action — a revoke is true the instant it lands.
pub struct GrantTable {
    next: u64,
    caps: Vec<Capability>,
}

impl Default for GrantTable {
    fn default() -> Self {
        Self::new()
    }
}

impl GrantTable {
    pub const fn new() -> Self {
        Self {
            next: 1,
            caps: Vec::new(),
        }
    }

    /// Issue a grant and return its monotonic, provably-ordered nonce.
    pub fn grant(
        &mut self,
        account: AccountId,
        scope: Scope,
        ops: OpSet,
        deadline_ms: Option<u64>,
    ) -> CapNonce {
        let nonce = CapNonce(self.next);
        self.next += 1;
        self.caps.push(Capability {
            nonce,
            account,
            scope,
            ops,
            deadline_ms,
        });
        nonce
    }

    /// Check the axis point `(account, endpoint, op)` at time `now_ms`.
    /// Returns the authorizing `Capability` on admission.
    pub fn check(
        &self,
        account: AccountId,
        endpoint: EndpointId,
        op: OpCode,
        now_ms: u64,
    ) -> Result<&Capability, GrantError> {
        let mut found_account = false;
        let mut found_scope = false;
        for c in &self.caps {
            if c.account != account {
                continue;
            }
            found_account = true;
            if !matches!(c.scope, Scope::Endpoint(e) if e == endpoint) {
                continue;
            }
            found_scope = true;
            if let Some(deadline) = c.deadline_ms {
                if now_ms > deadline {
                    return Err(GrantError::Expired);
                }
            }
            if c.ops.contains(op) {
                return Ok(c);
            }
        }
        if !found_account {
            Err(GrantError::NoGrant)
        } else if !found_scope {
            Err(GrantError::ScopeMismatch)
        } else {
            Err(GrantError::ActionDenied)
        }
    }

    pub fn revoke(&mut self, nonce: CapNonce) -> bool {
        let before = self.caps.len();
        self.caps.retain(|c| c.nonce != nonce);
        self.caps.len() != before
    }

    pub fn revoke_account(&mut self, account: AccountId) -> usize {
        let before = self.caps.len();
        self.caps.retain(|c| c.account != account);
        before - self.caps.len()
    }

    pub fn revoke_endpoint(&mut self, endpoint: EndpointId) -> usize {
        let before = self.caps.len();
        self.caps
            .retain(|c| !matches!(c.scope, Scope::Endpoint(e) if e == endpoint));
        before - self.caps.len()
    }

    pub fn len(&self) -> usize {
        self.caps.len()
    }

    pub const fn is_empty(&self) -> bool {
        self.caps.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Capability> + '_ {
        self.caps.iter()
    }
}

/// Adapts a `GrantTable` to `aios_service_proto::CapabilityGate` with an
/// explicit clock, so the registry's gate and the table's expiry checks agree.
pub struct ClockGate<'a> {
    pub table: &'a GrantTable,
    pub now_ms: u64,
}

impl CapabilityGate for ClockGate<'_> {
    fn authorize(
        &self,
        account: AccountId,
        endpoint: EndpointId,
        op: OpCode,
    ) -> Result<(), CapDenied> {
        self.table
            .check(account, endpoint, op, self.now_ms)
            .map(|_| ())
            .map_err(|_| CapDenied)
    }
}

#[cfg(test)]
mod tests {
    use super::{GrantError, GrantTable};
    use crate::cap::Scope;
    use crate::opset::OpSet;
    use aios_service_proto::ids::{op, AccountId, CapNonce, EndpointId};

    const ALICE: AccountId = AccountId(1);
    const BOB: AccountId = AccountId(2);
    const SERIO: EndpointId = EndpointId(1);
    const BLK: EndpointId = EndpointId(2);
    const NOW: u64 = 1_000;

    fn opset() -> OpSet {
        OpSet::from_range(1..=2)
    }

    #[test]
    fn grants_and_checks_axis_points() {
        let mut t = GrantTable::new();
        t.grant(ALICE, Scope::Endpoint(SERIO), opset(), None);
        assert!(t.check(ALICE, SERIO, op(1), NOW).is_ok());
        assert!(t.check(ALICE, SERIO, op(2), NOW).is_ok());
    }

    #[test]
    fn denies_with_distinct_reasons() {
        let mut t = GrantTable::new();
        t.grant(ALICE, Scope::Endpoint(SERIO), opset(), None);

        assert_eq!(t.check(BOB, SERIO, op(1), NOW), Err(GrantError::NoGrant));
        assert_eq!(
            t.check(ALICE, BLK, op(1), NOW),
            Err(GrantError::ScopeMismatch)
        );
        assert_eq!(
            t.check(ALICE, SERIO, op(9), NOW),
            Err(GrantError::ActionDenied)
        );
    }

    #[test]
    fn respects_lifetime() {
        let mut t = GrantTable::new();
        t.grant(ALICE, Scope::Endpoint(SERIO), opset(), Some(NOW + 100));
        assert!(t.check(ALICE, SERIO, op(1), NOW + 99).is_ok());
        assert_eq!(
            t.check(ALICE, SERIO, op(1), NOW + 101),
            Err(GrantError::Expired)
        );
    }

    #[test]
    fn revoke_is_instant() {
        let mut t = GrantTable::new();
        let n = t.grant(ALICE, Scope::Endpoint(SERIO), opset(), None);
        assert!(t.revoke(n));
        assert_eq!(t.check(ALICE, SERIO, op(1), NOW), Err(GrantError::NoGrant));
    }

    #[test]
    fn revoke_by_account_and_endpoint() {
        let mut t = GrantTable::new();
        t.grant(ALICE, Scope::Endpoint(SERIO), opset(), None);
        t.grant(ALICE, Scope::Endpoint(BLK), opset(), None);
        t.grant(BOB, Scope::Endpoint(SERIO), opset(), None);

        assert_eq!(t.revoke_endpoint(SERIO), 2);
        assert_eq!(t.len(), 1);

        let mut t = GrantTable::new();
        t.grant(ALICE, Scope::Endpoint(SERIO), opset(), None);
        assert_eq!(t.revoke_account(ALICE), 1);
        assert_eq!(t.revoke_account(ALICE), 0);
    }

    #[test]
    fn nonces_are_monotonic() {
        let mut t = GrantTable::new();
        let a = t.grant(ALICE, Scope::Endpoint(SERIO), opset(), None);
        let b = t.grant(ALICE, Scope::Endpoint(BLK), opset(), None);
        let c = t.grant(BOB, Scope::Endpoint(SERIO), opset(), None);
        assert!(a < b && b < c);
        assert_eq!(a, CapNonce(1));
    }
}
