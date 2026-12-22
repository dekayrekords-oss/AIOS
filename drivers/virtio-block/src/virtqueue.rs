//! Split-virtqueue descriptor and chain ownership, as a typed model.
//!
//! A real split virtqueue is a DMA-visible memory layout (descriptor table,
//! available ring, used ring). What the *driver* must get right — and what
//! this module models exactly — is the ownership bookkeeping around it:
//!
//! - descriptors come from a fixed pool; a chain reserves as many
//!   descriptors as it has parts and owns them until reclaimed;
//! - `avail_idx` free-runs over u16 (it wraps; consumers compare wrapped
//!   values, the driver never needs the index itself except to hand to the
//!   device);
//! - a chain is reclaimed exactly once — double reclaim is an error, which
//!   catches both driver bugs and stale device completions;
//! - reset returns every chain at once.

use alloc::vec::Vec;

/// Maximum split-virtqueue size per the virtio spec.
pub const MAX_QUEUE_SIZE: u16 = 32768;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueError {
    /// Queue size must be a power of two in [1, 32768].
    BadSize,
    /// Not enough free descriptors for the chain.
    Full,
    /// Host bookkeeping could not reserve memory; nothing was published.
    AllocationRefused,
    /// The chain is not outstanding (never pushed, or already reclaimed).
    NotOwned(u16),
}

/// One descriptor's transfer direction and length, before it is tied to
/// actual DMA memory. Exactly one of the lengths should be non-zero for
/// virtio-blk parts; both zero is a zero-length descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Desc {
    /// Bytes the device reads (driver -> device).
    pub read_len: u32,
    /// Bytes the device writes (device -> driver).
    pub write_len: u32,
}

impl Desc {
    pub fn to_device(len: u32) -> Self {
        Desc {
            read_len: len,
            write_len: 0,
        }
    }
    pub fn from_device(len: u32) -> Self {
        Desc {
            read_len: 0,
            write_len: len,
        }
    }
}

#[derive(Debug)]
pub struct SplitVirtqueue {
    size: u16,
    /// Free descriptor indices (stack order).
    free: Vec<u16>,
    /// Outstanding chains: head descriptor -> its members, in chain order.
    chains: Vec<Option<Vec<u16>>>,
    outstanding: usize,
    /// Free-running available-ring index; increments once per pushed chain.
    avail_idx: u16,
}

impl SplitVirtqueue {
    pub fn new(size: u16) -> Result<Self, QueueError> {
        Self::new_with_reservation(size, &mut || Ok(()))
    }

    pub(crate) fn new_with_reservation(
        size: u16,
        admit: &mut impl FnMut() -> Result<(), QueueError>,
    ) -> Result<Self, QueueError> {
        if size == 0 || size > MAX_QUEUE_SIZE || !size.is_power_of_two() {
            return Err(QueueError::BadSize);
        }
        let mut free = Vec::new();
        reserve(&mut free, size as usize, admit)?;
        let mut chains = Vec::new();
        reserve(&mut chains, size as usize, admit)?;
        for i in (0..size).rev() {
            free.push(i);
        }
        chains.resize_with(size as usize, || None);
        Ok(SplitVirtqueue {
            size,
            free,
            chains,
            outstanding: 0,
            avail_idx: 0,
        })
    }

    pub fn size(&self) -> u16 {
        self.size
    }

    pub fn num_free(&self) -> u16 {
        self.free.len() as u16
    }

    /// Free-running avail index (wraps at 2^16).
    pub fn avail_idx(&self) -> u16 {
        self.avail_idx
    }

    /// Number of outstanding (device-visible or completed-but-unreclaimed)
    /// chains.
    pub fn chains_outstanding(&self) -> usize {
        self.outstanding
    }

    /// Push one chain: reserve `chain.len()` descriptors and advance
    /// `avail_idx` by one. Returns the head descriptor index, which the
    /// device echoes back in the used ring.
    pub fn push_chain(&mut self, chain: &[Desc]) -> Result<u16, QueueError> {
        self.push_chain_with_reservation(chain, &mut || Ok(()))
    }

    pub(crate) fn push_chain_with_reservation(
        &mut self,
        chain: &[Desc],
        admit: &mut impl FnMut() -> Result<(), QueueError>,
    ) -> Result<u16, QueueError> {
        if chain.is_empty() || chain.len() > self.free.len() {
            return Err(QueueError::Full);
        }
        // Admit the member storage before changing descriptor ownership or
        // avail_idx. Copy the old drain order exactly (including the head).
        let mut reserved = Vec::new();
        reserve(&mut reserved, chain.len(), admit)?;
        let first = self.free.len() - chain.len();
        reserved.extend_from_slice(&self.free[first..]);
        let head = reserved[0];
        self.free.truncate(first);
        self.chains[head as usize] = Some(reserved);
        self.outstanding += 1;
        self.avail_idx = self.avail_idx.wrapping_add(1);
        Ok(head)
    }

    /// Descriptor indices of an outstanding chain, in chain order.
    ///
    /// A backend that owns real descriptor memory needs these to link the
    /// chain; the model itself never dereferences them.
    pub fn chain_parts(&self, head: u16) -> Option<&[u16]> {
        self.chains.get(head as usize)?.as_deref()
    }

    /// Reclaim a completed chain, returning its descriptors to the pool.
    /// Each chain may be reclaimed exactly once.
    pub fn reclaim_chain(&mut self, head: u16) -> Result<(), QueueError> {
        match self.chains.get_mut(head as usize).and_then(Option::take) {
            Some(parts) => {
                self.outstanding -= 1;
                for d in parts.into_iter().rev() {
                    self.free.push(d);
                }
                Ok(())
            }
            None => Err(QueueError::NotOwned(head)),
        }
    }

    /// Reset: return every outstanding chain at once. Used on device reset,
    /// where the device side is known to have dropped all references.
    pub fn reset_all(&mut self) -> usize {
        let n = self.outstanding;
        // The old map visited heads in ascending order. Walk fixed slots in
        // that same order, without allocating a temporary head list.
        for head in 0..self.size {
            if self.chains[head as usize].is_some() {
                let _ = self.reclaim_chain(head);
            }
        }
        n
    }
}

/// The admission hook exercises the same fallible production path in host
/// tests. Successful admission still has to pass the real allocator.
pub(crate) fn reserve<T>(
    values: &mut Vec<T>,
    additional: usize,
    admit: &mut impl FnMut() -> Result<(), QueueError>,
) -> Result<(), QueueError> {
    admit()?;
    values
        .try_reserve_exact(additional)
        .map_err(|_| QueueError::AllocationRefused)?;
    if values.capacity().saturating_sub(values.len()) < additional {
        return Err(QueueError::AllocationRefused);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(n: u32) -> Desc {
        Desc::to_device(n)
    }

    #[test]
    fn new_rejects_bad_sizes() {
        assert!(matches!(SplitVirtqueue::new(0), Err(QueueError::BadSize)));
        assert!(matches!(SplitVirtqueue::new(3), Err(QueueError::BadSize))); // not a power of two
        assert!(matches!(
            SplitVirtqueue::new(40_000),
            Err(QueueError::BadSize)
        ));
        assert!(SplitVirtqueue::new(1).is_ok());
        assert!(SplitVirtqueue::new(1024).is_ok());
    }

    #[test]
    fn push_and_reclaim_roundtrip_restores_free_count() {
        let mut q = SplitVirtqueue::new(8).unwrap();
        assert_eq!(q.num_free(), 8);
        let h1 = q.push_chain(&[d(16), d(512), d(1)]).unwrap();
        assert_eq!(q.num_free(), 5);
        assert_eq!(q.chains_outstanding(), 1);
        let h2 = q.push_chain(&[d(16), d(512), d(1)]).unwrap();
        assert_ne!(h1, h2);
        assert_eq!(q.avail_idx(), 2);
        q.reclaim_chain(h1).unwrap();
        assert_eq!(q.num_free(), 5);
        q.reclaim_chain(h2).unwrap();
        assert_eq!(q.num_free(), 8);
        assert_eq!(q.chains_outstanding(), 0);
    }

    #[test]
    fn full_queue_refuses_the_chain() {
        let mut q = SplitVirtqueue::new(4).unwrap();
        for _ in 0..4 {
            q.push_chain(&[d(1)]).unwrap();
        }
        assert_eq!(q.num_free(), 0);
        assert_eq!(q.push_chain(&[d(1)]), Err(QueueError::Full));
        // A chain larger than the whole queue is refused even when empty.
        let mut q2 = SplitVirtqueue::new(4).unwrap();
        assert_eq!(q2.push_chain(&[d(1); 5]), Err(QueueError::Full));
        assert_eq!(q2.num_free(), 4);
    }

    #[test]
    fn double_reclaim_is_rejected() {
        let mut q = SplitVirtqueue::new(4).unwrap();
        let h = q.push_chain(&[d(16), d(1)]).unwrap();
        q.reclaim_chain(h).unwrap();
        assert_eq!(q.reclaim_chain(h), Err(QueueError::NotOwned(h)));
        assert_eq!(q.num_free(), 4);
        // A head that was never pushed is also NotOwned.
        assert_eq!(q.reclaim_chain(3), Err(QueueError::NotOwned(3)));
    }

    #[test]
    fn avail_idx_free_runs_and_wraps() {
        let mut q = SplitVirtqueue::new(4).unwrap();
        let d1 = [d(1)];
        // Drive one full u16 wrap of the avail index: 65536 push/reclaim
        // cycles. The model must never wedge or reuse outstanding state.
        for i in 0..=u32::from(u16::MAX) + 1 {
            let h = q
                .push_chain(&d1)
                .expect("queue must free its descriptor each cycle");
            assert_eq!(q.reclaim_chain(h), Ok(()));
            let want = (i as u16).wrapping_add(1);
            assert_eq!(q.avail_idx(), want);
        }
    }

    #[test]
    fn reset_all_returns_every_chain() {
        let mut q = SplitVirtqueue::new(8).unwrap();
        q.push_chain(&[d(16), d(512), d(1)]).unwrap();
        q.push_chain(&[d(16), d(512), d(1)]).unwrap();
        q.push_chain(&[d(1)]).unwrap();
        assert_eq!(q.reset_all(), 3);
        assert_eq!(q.num_free(), 8);
        assert_eq!(q.chains_outstanding(), 0);
        // Reclaimed heads are gone: reclaiming them now is NotOwned.
        // (Just verify the pool is whole again.)
        assert!(q.push_chain(&[d(16); 8]).is_ok());
    }

    #[test]
    fn exhaustion_then_full_recovery_restores_the_pool() {
        // 16 descriptors hold exactly 5 three-descriptor chains (15 used,
        // one spare). Pushing a 6th must fail cleanly without mutating the
        // pool, and reclaiming every outstanding chain must return the free
        // count and outstanding count to their starting values.
        let mut q = SplitVirtqueue::new(16).unwrap();
        assert_eq!(q.num_free(), 16);
        let chain = [d(16), d(512), d(1)];
        let mut heads = Vec::new();
        for _ in 0..5 {
            heads.push(q.push_chain(&chain).unwrap());
        }
        assert_eq!(q.num_free(), 1);
        assert_eq!(q.chains_outstanding(), 5);
        assert_eq!(q.avail_idx(), 5);

        // Refused cleanly: no partial reservation, counts untouched.
        assert_eq!(q.push_chain(&chain), Err(QueueError::Full));
        assert_eq!(q.num_free(), 1);
        assert_eq!(q.chains_outstanding(), 5);

        // Reclaim every chain exactly once: the pool is whole again.
        for h in heads {
            q.reclaim_chain(h).unwrap();
        }
        assert_eq!(q.num_free(), 16);
        assert_eq!(q.chains_outstanding(), 0);
        // And the queue accepts work again, including a chain that uses the
        // every descriptor at once.
        assert!(q.push_chain(&[d(1); 16]).is_ok());
        q.reset_all();
        assert_eq!(q.num_free(), 16);
    }
    #[test]
    fn construction_refuses_each_reservation_then_retries() {
        for fail_at in 1..=2 {
            let mut calls = 0;
            let result = SplitVirtqueue::new_with_reservation(8, &mut || {
                calls += 1;
                if calls == fail_at {
                    Err(QueueError::AllocationRefused)
                } else {
                    Ok(())
                }
            });
            assert!(matches!(result, Err(QueueError::AllocationRefused)));
            assert_eq!(calls, fail_at);
            let mut q = SplitVirtqueue::new(8).unwrap();
            assert_eq!(q.num_free(), 8);
            assert_eq!(q.chains_outstanding(), 0);
            let head = q.push_chain(&[d(16), d(512), d(1)]).unwrap();
            assert_eq!(head, 2);
            assert_eq!(q.chain_parts(head), Some(&[2, 1, 0][..]));
            q.reclaim_chain(head).unwrap();
            assert_eq!(q.num_free(), 8);
        }
    }

    #[test]
    fn actual_reserve_overflow_is_reported_without_growth() {
        let mut values: Vec<u64> = Vec::new();
        let mut calls = 0;
        assert_eq!(
            reserve(&mut values, usize::MAX, &mut || {
                calls += 1;
                Ok(())
            }),
            Err(QueueError::AllocationRefused)
        );
        assert_eq!(calls, 1);
        assert!(values.is_empty());
        assert_eq!(values.capacity(), 0);
    }

    #[test]
    fn chain_refusal_preserves_ownership_index_and_descriptor_order() {
        let mut q = SplitVirtqueue::new(8).unwrap();
        let first = q.push_chain(&[d(16), d(512), d(1)]).unwrap();
        let free = q.free.clone();
        let capacities = (q.free.capacity(), q.chains.capacity());
        let mut calls = 0;
        assert_eq!(
            q.push_chain_with_reservation(&[d(16), d(512), d(1)], &mut || {
                calls += 1;
                Err(QueueError::AllocationRefused)
            }),
            Err(QueueError::AllocationRefused)
        );
        assert_eq!(calls, 1);
        assert_eq!(q.free, free);
        assert_eq!(q.chains_outstanding(), 1);
        assert_eq!(q.avail_idx(), 1);
        assert_eq!(q.chain_parts(first), Some(&[2, 1, 0][..]));
        let second = q.push_chain(&[d(16), d(512), d(1)]).unwrap();
        assert_eq!(second, 5);
        assert_eq!(q.chain_parts(second), Some(&[5, 4, 3][..]));
        assert_eq!(q.avail_idx(), 2);
        q.reclaim_chain(first).unwrap();
        q.reclaim_chain(second).unwrap();
        assert_eq!(q.num_free(), 8);
        assert_eq!(q.chains_outstanding(), 0);
        assert_eq!((q.free.capacity(), q.chains.capacity()), capacities);
        assert_eq!(
            q.reclaim_chain(u16::MAX),
            Err(QueueError::NotOwned(u16::MAX))
        );
    }

    #[test]
    fn reset_preserves_ascending_head_reclaim_order_and_capacity() {
        let mut q = SplitVirtqueue::new(8).unwrap();
        let capacities = (q.free.capacity(), q.chains.capacity());
        assert_eq!(q.push_chain(&[d(1); 3]), Ok(2));
        assert_eq!(q.push_chain(&[d(1); 3]), Ok(5));
        assert_eq!(q.push_chain(&[d(1)]), Ok(6));
        // A refused next allocation cannot interfere with returning the
        // already owned chains. Reset itself takes no reservation path.
        assert_eq!(
            q.push_chain_with_reservation(&[d(1)], &mut || Err(QueueError::AllocationRefused)),
            Err(QueueError::AllocationRefused)
        );
        assert_eq!(q.reset_all(), 3);
        assert_eq!(q.free.as_slice(), &[7, 0, 1, 2, 3, 4, 5, 6]);
        assert_eq!(q.avail_idx(), 3);
        assert_eq!(q.chains_outstanding(), 0);
        assert_eq!((q.free.capacity(), q.chains.capacity()), capacities);
        assert_eq!(q.reset_all(), 0);
        let head = q.push_chain(&[d(1); 8]).unwrap();
        assert_eq!(head, 7);
        assert_eq!(q.chain_parts(head), Some(&[7, 0, 1, 2, 3, 4, 5, 6][..]));
        q.reclaim_chain(head).unwrap();
        assert_eq!(q.num_free(), 8);
        assert_eq!((q.free.capacity(), q.chains.capacity()), capacities);
    }
}
