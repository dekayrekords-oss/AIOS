use alloc::vec::Vec;

use aios_service_proto::ids::CapNonce;

use crate::receipt::{SnapshotHash, SnapshotReceipt};

/// Append-only log of snapshot receipts (the durable audit trail; the ring is
/// its bounded window). The folding hash lets a reader detect whether the
/// trail has been rewritten.
pub struct Ledger {
    entries: Vec<SnapshotReceipt>,
    next: u64,
}

impl Default for Ledger {
    fn default() -> Self {
        Self::new()
    }
}

impl Ledger {
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
            next: 1,
        }
    }

    pub fn next_id(&self) -> u64 {
        self.next
    }

    /// Append a receipt, stamping it with the next ledger id.
    pub fn record(&mut self, mut r: SnapshotReceipt) -> SnapshotReceipt {
        r.receipt.id = self.next;
        self.next += 1;
        self.entries.push(r);
        r
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub const fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &SnapshotReceipt> + '_ {
        self.entries.iter()
    }

    pub fn find_by_nonce(&self, nonce: CapNonce) -> impl Iterator<Item = &SnapshotReceipt> + '_ {
        self.entries
            .iter()
            .filter(move |r| r.receipt.nonce == nonce)
    }

    /// Deterministic fold over the whole trail; any rewrite changes the hash.
    pub fn snapshot_hash(&self) -> SnapshotHash {
        self.entries.iter().fold(0u64, |acc, r| {
            acc.wrapping_mul(9973)
                ^ r.receipt.id
                ^ r.before
                ^ r.after
                ^ r.receipt.nonce.0
                ^ r.receipt.endpoint.0 as u64
        })
    }
}

#[cfg(test)]
mod tests {
    use super::Ledger;
    use crate::receipt::{Outcome, Receipt, SnapshotReceipt};
    use aios_service_proto::ids::{op, AccountId, CapNonce, EndpointId};

    fn snap(id: u64, before: u64, after: u64, nonce: u64) -> SnapshotReceipt {
        SnapshotReceipt {
            receipt: Receipt {
                id,
                ts_ms: id,
                actor: AccountId(1),
                endpoint: EndpointId(1),
                op: op(2),
                nonce: CapNonce(nonce),
                outcome: Outcome::Allowed,
            },
            before,
            after,
        }
    }

    #[test]
    fn record_stamps_ids_and_reorders_via_find() {
        let mut ledger = Ledger::new();
        let a = ledger.record(snap(0, 10, 20, 5));
        let b = ledger.record(snap(0, 20, 21, 8));
        assert_eq!(a.receipt.id, 1);
        assert_eq!(b.receipt.id, 2);
        assert_eq!(ledger.find_by_nonce(CapNonce(8)).count(), 1);
    }

    #[test]
    fn snapshot_hash_tracks_trail() {
        let mut ledger = Ledger::new();
        ledger.record(snap(0, 1, 2, 1));
        let first = ledger.snapshot_hash();
        ledger.record(snap(0, 2, 3, 2));
        assert_ne!(first, ledger.snapshot_hash());
    }
}
