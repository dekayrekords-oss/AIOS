use crate::receipt::Receipt;

/// Bounded, wrap-preserving audit ring. When full, the oldest receipt is
/// overwritten (the ring is a window; the `Ledger` is the durable log).
/// Iteration order is oldest → newest regardless of wrap state.
pub struct AuditRing<const N: usize> {
    buf: [Option<Receipt>; N],
    head: usize,
    len: usize,
}

impl<const N: usize> Default for AuditRing<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> AuditRing<N> {
    pub const fn new() -> Self {
        Self {
            buf: [const { None }; N],
            head: 0,
            len: 0,
        }
    }

    /// Push a receipt. Returns `true` if the oldest entry was overwritten
    /// (the ring just became full or stayed full).
    pub fn push(&mut self, r: Receipt) -> bool {
        if self.buf[self.head].is_some() {
            self.buf[self.head] = Some(r);
            self.head = (self.head + 1) % N;
            self.len = N;
            return true;
        }
        self.buf[self.head] = Some(r);
        self.len += 1;
        self.head = (self.head + 1) % N;
        false
    }

    pub const fn len(&self) -> usize {
        self.len
    }

    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub const fn capacity(&self) -> usize {
        N
    }

    pub fn last(&self) -> Option<&Receipt> {
        if self.len == 0 {
            return None;
        }
        self.buf[(self.head + N - 1) % N].as_ref()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Receipt> + '_ {
        (0..self.len).filter_map(move |i| self.buf[(self.head + N - self.len + i) % N].as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::AuditRing;
    use crate::receipt::{Outcome, Receipt};
    use aios_service_proto::ids::{op, AccountId, CapNonce, EndpointId};

    fn receipt(id: u64) -> Receipt {
        Receipt {
            id,
            ts_ms: id,
            actor: AccountId(1),
            endpoint: EndpointId(1),
            op: op(2),
            nonce: CapNonce(id),
            outcome: Outcome::Allowed,
        }
    }

    #[test]
    fn ordered_iteration() {
        let mut ring: AuditRing<4> = AuditRing::new();
        for i in 1..=3 {
            ring.push(receipt(i));
        }
        let ids = ring.iter().map(|r| r.id).collect::<Vec<_>>();
        assert_eq!(ids, vec![1, 2, 3]);
        assert_eq!(ring.last().unwrap().id, 3);
        assert_eq!(ring.len(), 3);
    }

    #[test]
    fn overflow_overwrites_oldest_keeps_order() {
        let mut ring: AuditRing<4> = AuditRing::new();
        for i in 1..=6 {
            ring.push(receipt(i));
        }
        let ids = ring.iter().map(|r| r.id).collect::<Vec<_>>();
        assert_eq!(ids, vec![3, 4, 5, 6]);
        assert_eq!(ring.len(), ring.capacity());
        assert_eq!(ring.last().unwrap().id, 6);
    }

    #[test]
    fn push_reports_overwrite() {
        let mut ring: AuditRing<2> = AuditRing::new();
        assert!(!ring.push(receipt(1)));
        assert!(!ring.push(receipt(2)));
        assert!(ring.push(receipt(3)));
    }

    #[test]
    fn empty_ring() {
        let ring: AuditRing<8> = AuditRing::new();
        assert!(ring.is_empty());
        assert_eq!(ring.last(), None);
    }
}
