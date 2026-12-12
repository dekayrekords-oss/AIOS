use aios_service_proto::ids::{AccountId, CapNonce, EndpointId, OpCode};

/// Trivial stand-in snapshot hash. Replaceable by a real hash (and required to
/// shift to one by Phase 15's checkpoint compares); kept deterministic for the
/// unit-testable contract.
pub type SnapshotHash = u64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Allowed,
    Denied,
}

/// One audited driver operation. `nonce` is the grant that authorized it —
/// provable in order and linkable to the capability DB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Receipt {
    pub id: u64,
    pub ts_ms: u64,
    pub actor: AccountId,
    pub endpoint: EndpointId,
    pub op: OpCode,
    pub nonce: CapNonce,
    pub outcome: Outcome,
}

/// A receipt for an op that can be compared: hashes of the world state before
/// and after prove exactly what the capability changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotReceipt {
    pub receipt: Receipt,
    pub before: SnapshotHash,
    pub after: SnapshotHash,
}

impl SnapshotReceipt {
    pub const fn changed(&self) -> bool {
        self.before != self.after
    }

    pub const fn delta(&self) -> SnapshotHash {
        self.before ^ self.after
    }

    pub fn compare<'a>(
        before: &'a SnapshotReceipt,
        after: &'a SnapshotReceipt,
    ) -> SnapshotDelta<'a> {
        SnapshotDelta {
            before,
            after,
            same_actor: before.receipt.actor == after.receipt.actor,
            same_nonce: before.receipt.nonce == after.receipt.nonce,
            state_delta: before.before ^ after.after,
        }
    }
}

/// The kind of "this is what two snapshots prove" evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotDelta<'a> {
    pub before: &'a SnapshotReceipt,
    pub after: &'a SnapshotReceipt,
    pub same_actor: bool,
    pub same_nonce: bool,
    pub state_delta: SnapshotHash,
}

#[cfg(test)]
mod tests {
    use super::{Outcome, Receipt, SnapshotReceipt};
    use aios_service_proto::ids::{op, AccountId, CapNonce, EndpointId};

    #[test]
    fn snapshot_receipt_detects_change() {
        let r = |before, after| SnapshotReceipt {
            receipt: Receipt {
                id: 1,
                ts_ms: 0,
                actor: AccountId(1),
                endpoint: EndpointId(2),
                op: op(3),
                nonce: CapNonce(7),
                outcome: Outcome::Allowed,
            },
            before,
            after,
        };
        let untouched = r(0x11, 0x11);
        let touched = r(0x11, 0x99);
        assert!(!untouched.changed());
        assert!(touched.changed());
        assert_eq!(touched.delta(), 0x11 ^ 0x99);
    }

    #[test]
    fn compare_pins_actor_and_nonce() {
        let a = SnapshotReceipt {
            receipt: Receipt {
                id: 1,
                ts_ms: 1,
                actor: AccountId(1),
                endpoint: EndpointId(2),
                op: op(3),
                nonce: CapNonce(7),
                outcome: Outcome::Allowed,
            },
            before: 10,
            after: 20,
        };
        let b = SnapshotReceipt {
            receipt: Receipt {
                id: 2,
                ts_ms: 2,
                actor: AccountId(1),
                endpoint: EndpointId(2),
                op: op(3),
                nonce: CapNonce(8),
                outcome: Outcome::Allowed,
            },
            before: 20,
            after: 21,
        };
        let d = SnapshotReceipt::compare(&a, &b);
        assert!(d.same_actor);
        assert!(!d.same_nonce);
        assert_eq!(d.state_delta, 10 ^ 21);
    }
}
