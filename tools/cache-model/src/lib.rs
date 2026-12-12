//! Power-loss / cache-loss model for block devices — R14 evidence.
//!
//! Master-plan risk **R14** records that the tree cannot claim power-loss
//! durability, and names the reason precisely: *"Closing this needs a
//! cache-loss model the tree does not have."* This crate is that model.
//!
//! It is a **host-only verification model**. It is never linked into the
//! kernel and never touches a device; it exists to make durability claims
//! falsifiable, so that "durable" stops being an assertion and becomes a
//! statement about the set of media a power cut can leave behind.
//!
//! # The model
//!
//! A block device with a **volatile write-back cache**:
//!
//! - [`CacheModel::write`] stages bytes in the cache. The medium is unchanged.
//! - [`CacheModel::flush`] persists the whole cache, in issue order, and
//!   reports completion. This is the only operation that changes the medium.
//! - A power cut discards whatever is still cached — but *not necessarily all
//!   of it*. A write-back cache may already have written some sectors back.
//!   So the set of media a power cut can produce is the **power set** of the
//!   outstanding writes, not a single state.
//!
//! # What "durable" means here
//!
//! A value is durable only when **exactly one** post-cut medium is possible
//! for its sector ([`CacheModel::is_durable`]). Anything else is a *range* of
//! outcomes, and a range is not a guarantee.
//!
//! Two consequences this model makes explicit, both of which the R14 text
//! depends on:
//!
//! 1. **A write with no flush after it is not durable.** Two outcomes are
//!    possible — the write landed, or it did not.
//! 2. **A flush makes every write issued before it durable**, because the
//!    cache is empty afterwards and there is nothing left to lose.
//!
//! There is one honest subtlety: a write whose bytes already equal the
//! persisted contents is trivially durable without a flush, because losing it
//! changes nothing. The model reports that rather than hiding it.
//!
//! # Assumptions, stated as limits
//!
//! - **Per-sector ordering is preserved.** For one LBA, if several cached
//!   writes land, the highest-sequence one wins. Writes to *different* LBAs
//!   may land in any order — that is the hazard the model is built to expose.
//! - **No torn sectors.** A cached write either lands whole or not at all.
//!   Modelling partial-sector writes needs a medium-level detail (512e vs
//!   4Kn, FUA semantics) that this tree does not have; see the R14 doc §5.
//! - **Enumeration is bounded.** Outcomes are `2^cached_writes`, so the model
//!   refuses to enumerate past [`CacheModel::DEFAULT_MAX_CACHED`] rather than
//!   allocate an unbounded set.

use std::collections::BTreeSet;

/// One write staged in the volatile cache.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CachedWrite {
    seq: u64,
    lba: u64,
    data: Vec<u8>,
}

/// Why an operation was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelError {
    /// The LBA is outside the modelled medium.
    OutOfBounds,
    /// The data length is not exactly one sector.
    BadLength,
    /// Enumerating every outcome would require more than the cap allows.
    TooManyOutcomes,
}

/// A block device with a volatile write-back cache, plus the set of media a
/// power cut can produce from it.
#[derive(Debug, Clone)]
pub struct CacheModel {
    sector_size: usize,
    sectors: u64,
    /// The persisted medium.
    medium: Vec<u8>,
    /// Outstanding writes, in issue order.
    cache: Vec<CachedWrite>,
    seq: u64,
    flushes: u64,
    max_cached: usize,
}

impl CacheModel {
    /// Cap on outstanding writes, so `2^cache` stays enumerable.
    pub const DEFAULT_MAX_CACHED: usize = 16;

    /// A medium of `sectors` sectors, each `sector_size` bytes, filled with
    /// `fill`.
    pub fn new(sectors: u64, sector_size: usize, fill: u8) -> Self {
        assert!(sector_size > 0, "sector_size must be non-zero");
        Self {
            sector_size,
            sectors,
            medium: vec![fill; (sectors as usize) * sector_size],
            cache: Vec::new(),
            seq: 0,
            flushes: 0,
            max_cached: Self::DEFAULT_MAX_CACHED,
        }
    }

    /// Override the outstanding-write cap (tests use a small one).
    pub fn with_max_cached(mut self, max: usize) -> Self {
        self.max_cached = max;
        self
    }

    pub fn sector_size(&self) -> usize {
        self.sector_size
    }

    pub fn sectors(&self) -> u64 {
        self.sectors
    }

    /// Stage a write in the volatile cache. The medium does not change.
    pub fn write(&mut self, lba: u64, data: &[u8]) -> Result<(), ModelError> {
        if lba >= self.sectors {
            return Err(ModelError::OutOfBounds);
        }
        if data.len() != self.sector_size {
            return Err(ModelError::BadLength);
        }
        if self.cache.len() >= self.max_cached {
            return Err(ModelError::TooManyOutcomes);
        }
        self.seq += 1;
        self.cache.push(CachedWrite {
            seq: self.seq,
            lba,
            data: data.to_vec(),
        });
        Ok(())
    }

    /// Persist the whole cache in issue order and report completion. After
    /// this the cache is empty, so a power cut cannot lose anything staged
    /// before it.
    pub fn flush(&mut self) {
        let drained: Vec<CachedWrite> = self.cache.drain(..).collect();
        for w in drained {
            self.store(w.lba, &w.data);
        }
        self.flushes += 1;
    }

    /// Writes still in the volatile cache.
    pub fn cached_writes(&self) -> usize {
        self.cache.len()
    }

    /// Model a device reset that **discards** its volatile write cache.
    ///
    /// Whether a reset preserves acknowledged-but-unflushed writes is *device*
    /// behaviour, and it is not something a driver can observe. A device that
    /// drops its write-back cache on reset loses those writes outright — they
    /// are gone, not merely unflushed — and a `FLUSH` issued afterwards will
    /// report success having synchronized an empty cache.
    ///
    /// This method models that destructive reading. It is the one a durability
    /// claim must survive, and it is why a barrier issued after a reset cannot
    /// be used to argue that writes issued *before* the reset are durable.
    /// See [`crate::journal`] for the witness.
    ///
    /// Note the asymmetry with [`Self::flush`]: a flush *reports* completion
    /// because the caller asked for one. A reset reports nothing about the
    /// cache at all, so the driver has no basis for either reading and must
    /// take the weaker one.
    pub fn reset_discarding_cache(&mut self) {
        self.cache.clear();
    }

    /// Model a device reset that **preserves** its volatile write cache: the
    /// reset drops device-side references (queues, in-flight requests) but the
    /// staged writes are still there to be flushed later.
    ///
    /// The two reset models exist as a pair so that a test can state which
    /// reading it is relying on instead of leaving it implicit. Nothing in the
    /// driver can tell them apart, which is the whole difficulty.
    pub fn reset_preserving_cache(&mut self) {
        // Device-side references are not modelled here (the cache is the only
        // device state this model carries), so the cache is simply kept.
    }

    /// Completed flushes.
    pub fn flush_count(&self) -> u64 {
        self.flushes
    }

    /// The persisted contents of `lba`.
    pub fn persisted(&self, lba: u64) -> Vec<u8> {
        let off = (lba as usize) * self.sector_size;
        self.medium[off..off + self.sector_size].to_vec()
    }

    /// Every value a post-cut boot could observe at `lba`.
    ///
    /// The persisted value, plus the data of each outstanding write to that
    /// sector — because any subset of the cache may have landed.
    pub fn possible_values(&self, lba: u64) -> BTreeSet<Vec<u8>> {
        let mut out = BTreeSet::new();
        out.insert(self.persisted(lba));
        for w in self.cache.iter().filter(|w| w.lba == lba) {
            out.insert(w.data.clone());
        }
        out
    }

    /// True iff exactly one post-cut outcome is possible for `lba` — i.e. the
    /// sector's value is a guarantee, not a range.
    pub fn is_durable(&self, lba: u64) -> bool {
        self.possible_values(lba).len() == 1
    }

    /// Number of distinct media a power cut can produce: `2^cached_writes`.
    pub fn outcome_count(&self) -> Result<u64, ModelError> {
        let n = self.cache.len();
        if n >= 64 {
            return Err(ModelError::TooManyOutcomes);
        }
        Ok(1u64 << n)
    }

    /// Materialise outcome `mask`: bit `i` set means cached write `i` landed.
    /// Landed writes are applied in issue order, so for one LBA the
    /// highest-sequence landed write wins.
    pub fn materialize(&self, mask: u64) -> Result<Vec<u8>, ModelError> {
        let n = self.cache.len();
        if n >= 64 || mask >= (1u64 << n) {
            return Err(ModelError::TooManyOutcomes);
        }
        let mut m = self.clone();
        for (i, w) in self.cache.iter().enumerate() {
            if mask & (1u64 << i) != 0 {
                m.store(w.lba, &w.data);
            }
        }
        Ok(m.medium)
    }

    /// True iff `pred` holds for **every** medium a power cut can produce.
    ///
    /// This is the shape a durability claim must take: not "recovery works",
    /// but "recovery works in every outcome the cache permits".
    pub fn all_outcomes_hold<F>(&self, pred: F) -> Result<bool, ModelError>
    where
        F: Fn(&[u8], usize) -> bool,
    {
        for mask in 0..self.outcome_count()? {
            let medium = self.materialize(mask)?;
            if !pred(&medium, self.sector_size) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The smallest mask for which `pred` fails, if any — the witness that a
    /// claim does not hold. This is what makes a failure reproducible rather
    /// than merely "some outcome is bad".
    pub fn first_failing_outcome<F>(&self, pred: F) -> Result<Option<u64>, ModelError>
    where
        F: Fn(&[u8], usize) -> bool,
    {
        for mask in 0..self.outcome_count()? {
            let medium = self.materialize(mask)?;
            if !pred(&medium, self.sector_size) {
                return Ok(Some(mask));
            }
        }
        Ok(None)
    }

    /// Which cached writes landed under `mask`, as `(lba, seq)` pairs.
    pub fn landed(&self, mask: u64) -> Vec<(u64, u64)> {
        self.cache
            .iter()
            .enumerate()
            .filter(|(i, _)| mask & (1u64 << i) != 0)
            .map(|(_, w)| (w.lba, w.seq))
            .collect()
    }

    fn store(&mut self, lba: u64, data: &[u8]) {
        let off = (lba as usize) * self.sector_size;
        self.medium[off..off + self.sector_size].copy_from_slice(data);
    }
}

pub mod journal;

#[cfg(test)]
mod tests {
    use super::*;

    const SS: usize = 8; // small sectors keep the tests readable

    fn model(sectors: u64) -> CacheModel {
        CacheModel::new(sectors, SS, 0x00)
    }

    fn sector(byte: u8) -> Vec<u8> {
        vec![byte; SS]
    }

    #[test]
    fn write_without_flush_is_not_durable() {
        let mut m = model(4);
        m.write(0, &sector(0xAA)).unwrap();
        assert_eq!(m.cached_writes(), 1);
        assert_eq!(
            m.persisted(0),
            sector(0x00),
            "the medium must not change yet"
        );
        let possible = m.possible_values(0);
        assert_eq!(possible.len(), 2, "landed or not landed: {possible:?}");
        assert!(!m.is_durable(0));
    }

    #[test]
    fn flush_makes_a_write_durable() {
        let mut m = model(4);
        m.write(0, &sector(0xAA)).unwrap();
        m.flush();
        assert_eq!(m.cached_writes(), 0);
        assert_eq!(m.flush_count(), 1);
        assert_eq!(m.persisted(0), sector(0xAA));
        assert_eq!(m.possible_values(0).len(), 1);
        assert!(m.is_durable(0));
    }

    #[test]
    fn write_equal_to_persisted_is_trivially_durable() {
        // Losing this write changes nothing, so it is a guarantee without a
        // flush. The model reports it rather than hiding the case.
        let mut m = model(4);
        m.write(0, &sector(0x00)).unwrap();
        assert_eq!(m.cached_writes(), 1);
        assert!(m.is_durable(0), "a no-op write is trivially durable");
    }

    #[test]
    fn several_writes_to_one_sector_form_a_range() {
        let mut m = model(4);
        m.write(0, &sector(0xAA)).unwrap();
        m.write(0, &sector(0xBB)).unwrap();
        let possible = m.possible_values(0);
        assert_eq!(possible.len(), 3, "old, 0xAA or 0xBB: {possible:?}");
        assert!(possible.contains(&sector(0x00)));
        assert!(possible.contains(&sector(0xAA)));
        assert!(possible.contains(&sector(0xBB)));
    }

    #[test]
    fn flush_persists_in_issue_order() {
        let mut m = model(4);
        m.write(0, &sector(0xAA)).unwrap();
        m.write(0, &sector(0xBB)).unwrap();
        m.flush();
        assert_eq!(m.persisted(0), sector(0xBB), "the later write wins");
    }

    /// The hazard R14 exists for: two sectors written, no flush between them,
    /// and the cache may land the *later* write while losing the *earlier*
    /// one. A journal that stages a prepare record and then a finalize record
    /// with no flush between them can therefore be observed in a state its
    /// author never intended.
    #[test]
    fn a_later_write_may_land_while_an_earlier_one_is_lost() {
        let mut m = model(4);
        m.write(0, &sector(0x11)).unwrap(); // "prepare"
        m.write(1, &sector(0x22)).unwrap(); // "finalize"
        assert_eq!(m.outcome_count().unwrap(), 4);

        // Find the outcome where only the second write landed.
        let torn = (0..4)
            .find(|&mask| {
                let medium = m.materialize(mask).unwrap();
                medium[0] == 0x00 && medium[SS] == 0x22
            })
            .expect("an outcome exists where finalize landed and prepare did not");

        let landed = m.landed(torn);
        assert_eq!(landed, vec![(1, 2)], "only the later write survived");
        assert!(!m
            .all_outcomes_hold(|medium, _ss| medium[0] == 0x11)
            .unwrap());
    }

    /// The same sequence with a flush between the two writes cannot be torn:
    /// the flush makes the prepare durable before the finalize is even staged.
    #[test]
    fn a_flush_between_the_writes_removes_the_tear() {
        let mut m = model(4);
        m.write(0, &sector(0x11)).unwrap(); // "prepare"
        m.flush(); // <-- the missing link
        m.write(1, &sector(0x22)).unwrap(); // "finalize"
        m.flush();

        assert!(m.is_durable(0));
        assert!(m.is_durable(1));
        assert!(m
            .all_outcomes_hold(|medium, ss| medium[0] == 0x11 && medium[ss] == 0x22)
            .unwrap());
    }

    /// The predicate form a durability claim must take: "the recovery
    /// invariant holds in *every* outcome", and the witness when it does not.
    #[test]
    fn all_outcomes_hold_is_false_without_a_flush_and_true_with_one() {
        // Invariant: sector 0 must never be 0x11 unless sector 1 is also 0x22
        // (a "prepare implies finalize" style rule).
        let invariant = |medium: &[u8], ss: usize| medium[0] != 0x11 || medium[ss] == 0x22;

        let mut torn = model(4);
        torn.write(0, &sector(0x11)).unwrap();
        torn.write(1, &sector(0x22)).unwrap();
        assert!(
            !torn.all_outcomes_hold(invariant).unwrap(),
            "without a flush the invariant does not hold in every outcome"
        );
        let witness = torn
            .first_failing_outcome(invariant)
            .unwrap()
            .expect("a failing outcome exists");
        let medium = torn.materialize(witness).unwrap();
        assert_eq!((medium[0], medium[SS]), (0x11, 0x00));

        let mut safe = model(4);
        safe.write(0, &sector(0x11)).unwrap();
        safe.flush();
        safe.write(1, &sector(0x22)).unwrap();
        safe.flush();
        assert!(
            safe.all_outcomes_hold(invariant).unwrap(),
            "after a flush the invariant is a guarantee"
        );
        assert!(safe.first_failing_outcome(invariant).unwrap().is_none());
    }

    #[test]
    fn an_untouched_sector_is_durable() {
        let m = model(4);
        assert!(m.is_durable(2), "nothing cached, nothing to lose");
        assert_eq!(m.outcome_count().unwrap(), 1);
    }

    #[test]
    fn outcome_enumeration_is_capped_not_unbounded() {
        let mut m = model(64).with_max_cached(2);
        m.write(0, &sector(1)).unwrap();
        m.write(1, &sector(2)).unwrap();
        assert_eq!(m.outcome_count().unwrap(), 4);
        assert_eq!(
            m.write(2, &sector(3)),
            Err(ModelError::TooManyOutcomes),
            "the cap refuses rather than allocating 2^n"
        );
    }

    #[test]
    fn out_of_bounds_write_is_rejected() {
        let mut m = model(2);
        assert_eq!(m.write(2, &sector(1)), Err(ModelError::OutOfBounds));
        assert_eq!(m.cached_writes(), 0, "a refused write must not be staged");
    }

    #[test]
    fn wrong_length_write_is_rejected() {
        let mut m = model(2);
        assert_eq!(m.write(0, &[1, 2, 3]), Err(ModelError::BadLength));
        assert_eq!(m.cached_writes(), 0);
    }

    #[test]
    fn materialize_rejects_a_mask_beyond_the_outcome_set() {
        let mut m = model(2);
        m.write(0, &sector(1)).unwrap();
        assert!(m.materialize(2).is_err());
        assert!(m.materialize(1).is_ok());
    }
}
