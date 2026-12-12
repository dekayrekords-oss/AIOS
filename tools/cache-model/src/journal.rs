//! The `AGENT.CFG` / `AGENT.JRN` commit protocol, modelled over [`CacheModel`].
//!
//! This module exists to correct a specification error. An earlier document in
//! this lane stated the durability invariant as **"prepare implies finalize"**.
//! That is wrong, and wrong in the direction that matters: a *pending* journal
//! record is a legitimate state that exists **precisely because** finalization
//! has not happened. A crash between preparation and finalization is the normal
//! case the journal is built to survive, and demanding that a pending record
//! imply a finalized one would forbid the very state recovery exists to handle.
//!
//! # The real protocol
//!
//! Traced from `user/schedtask/src/main.rs` (`journal_write`, `write_cfg`,
//! `broker_recover`) and `storage/fatfs` (`file_create` overwrites from byte 0
//! and never shrinks — `flags.truncate` is a *separate* flag from
//! `flags.create`). Two single-sector logical records:
//!
//! - **`AGENT.JRN`** — 40 bytes at offset 0: 32 bytes of the previous value,
//!   a 4-byte little-endian digest, and a 1-byte state. State `1` = pending,
//!   `0` = finalized. Both the prepare and the finalize write bytes 0..40 of
//!   the *same* sector, so the finalize replaces the prepare in place.
//! - **`AGENT.CFG`** — 32 bytes at offset 0.
//!
//! The commit sequence, with the two barriers that make it correct:
//!
//! ```text
//!   1. write JRN {old, digest(new), state = 1}   -- prepare
//!   2. FLUSH                                     -- BARRIER 1
//!   3. write CFG {new}                           -- mutate
//!   4. (verify read-back)
//!   5. write JRN {old, 0, state = 0}             -- finalize
//!   6. FLUSH                                     -- BARRIER 2
//!   7. report Done
//! ```
//!
//! # The corrected invariants
//!
//! Recovery (`broker_recover`) is: *pending* ⇒ restore the configuration to the
//! recorded previous value, then finalize; *absent* or *finalized* ⇒ the
//! configuration stands; *anything else* ⇒ refuse.
//!
//! From that, two obligations — each with exactly one barrier carrying it:
//!
//! - **INV-1 `commit_implies_record`** — in every reachable medium, if recovery
//!   would leave the configuration as the *new* value, then the journal durably
//!   records `state == 0` **carrying this transaction's pre-state**. Carried by
//!   **BARRIER 1**: without it the mutation can land while the pending record
//!   does not, leaving a committed-looking configuration whose only journal
//!   evidence is a *stale* tombstone from a previous transaction — or, on the
//!   first transaction, no record at all.
//!
//!   The `old` field is load-bearing here and it is easy to miss why: a
//!   finalized tombstone is byte-identical to any *other* finalized tombstone
//!   except for the pre-state it carries. Checking `state == 0` alone is
//!   therefore too weak — a tombstone left by an earlier commit satisfies it.
//!   The record's pre-state must match *this* transaction's.
//! - **INV-2 `acknowledged_not_rolled_back`** — if the broker reported `Done`,
//!   then in every reachable medium recovery leaves the configuration as the
//!   *new* value. Carried by **BARRIER 2**: without it the finalize can be lost
//!   while the acknowledgement still goes out, so a later boot rolls back a
//!   mutation the caller was told had succeeded.
//!
//! Note what is **not** an invariant: *a pending record existing*. It is the
//! expected outcome of an interruption, and recovery's job is to roll it back.
//!
//! # How the implemented failure states map onto this model
//!
//! `BlockTransport::flush` can answer with `Unsupported`, `DeviceError`,
//! `Timeout`, `Reset`, `Busy` or `Exhausted`. From the durability standpoint
//! they collapse into exactly two, and the model must not blur them:
//!
//! - **the barrier happened** — `Ok(())`, and only `Ok(())`;
//! - **the barrier did not happen** — every other answer.
//!
//! The second group is modelled as *not calling* [`Protocol::flush`], and that
//! is not an approximation. A `Timeout` means the completion was not observed,
//! which is not "nothing landed": some of the staged writes may already have
//! reached the medium. The model already enumerates every subset of the
//! outstanding writes ([`CacheModel::materialize`]), so "the barrier did not
//! happen" is the *full* outcome set for that attempt, partial landings
//! included. It is therefore the conservative reading, and the only honest one.
//!
//! `Unsupported` is different in kind and has its own constructor
//! ([`Protocol::device_without_flush`]): the device has no mechanism to persist
//! anything, so the barrier does not exist rather than merely failing. §"the
//! invariants cannot hold" below is what that costs.
//!
//! # Assumptions, and what each one is load-bearing for
//!
//! - **Sector atomicity.** A record either lands whole or not at all; a *torn*
//!   record has no representation here ([`CacheModel::write`] accepts only a
//!   whole sector). The implementation writes 40 bytes at offset 0, and that is
//!   faithful only because recovery reads bytes 0..40 and nothing else — so
//!   "the sector holds the record" and "the record region holds the record" are
//!   the same fact for every decision recovery makes. If atomicity were false,
//!   recovery could read one record's state byte over another's `old` field and
//!   roll the configuration back to a value that was never any transaction's
//!   pre-state. **No barrier in this protocol can prevent that**; only the
//!   device's own atomicity guarantee can.
//! - **Per-sector write ordering.** For one LBA, the highest-sequence landed
//!   write wins. Writes to *different* LBAs may land in any order, which is the
//!   hazard the whole model exists to expose.
//! - **A reboot empties the cache.** Recovery runs against a medium, not
//!   against the pre-crash model whose cache no longer exists. That distinction
//!   is what [`Protocol::resumed_from`] exists to make explicit, and it matters:
//!   applying recovery's writes to a stale pre-crash model can leave a
//!   never-persisted write from the interrupted transaction in the cache, and
//!   then enumerate an outcome that the rebooted device cannot produce.

use crate::{CacheModel, ModelError};

/// Bytes of the configuration record.
pub const CFG_LEN: usize = 32;
/// Bytes of the journal record.
pub const JRN_LEN: usize = 40;
/// Journal state: the record is a tombstone, no mutation is in flight.
pub const STATE_FINALIZED: u8 = 0;
/// Journal state: a mutation is in flight and must be rolled back.
pub const STATE_PENDING: u8 = 1;
/// Sentinel for "no record here" — a value no real write produces, and what an
/// untouched `0xFF`-filled sector reads as.
pub const STATE_ABSENT: u8 = 0xFF;

/// Sector holding the journal record.
pub const LBA_JRN: u64 = 0;
/// Sector holding the configuration record.
pub const LBA_CFG: u64 = 1;
/// Modelled sector size. Real virtio-blk sectors are 512 and both records fit
/// inside one, which is what makes each record a single-sector write.
pub const SECTOR: usize = 512;
/// Fill for an unwritten sector.
pub const FILL: u8 = 0xFF;

/// What a journal sector says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JrnState {
    /// No record: the sector is untouched.
    Absent,
    /// State `0` — no mutation in flight.
    Finalized,
    /// State `1` — a mutation is in flight and must be rolled back.
    Pending,
    /// A state byte that is none of the above. Recovery must refuse it rather
    /// than guess; `broker_recover` exits non-zero here.
    Malformed(u8),
}

/// What recovery decides, given a medium.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recovery {
    /// The journal was absent or finalized: the configuration stands as found.
    Clean([u8; CFG_LEN]),
    /// The journal was pending: the configuration is rolled back to the value
    /// the record carried.
    RolledBack([u8; CFG_LEN]),
    /// The journal was unreadable. Recovery refuses; it must not guess.
    Refused(u8),
}

impl Recovery {
    /// The configuration value recovery would leave behind, if it decided.
    pub fn config(self) -> Option<[u8; CFG_LEN]> {
        match self {
            Recovery::Clean(c) | Recovery::RolledBack(c) => Some(c),
            Recovery::Refused(_) => None,
        }
    }
}

/// Read the journal state out of a materialised medium.
pub fn jrn_state(medium: &[u8], sector: usize) -> JrnState {
    let off = (LBA_JRN as usize) * sector + 36;
    match medium[off] {
        STATE_ABSENT => JrnState::Absent,
        STATE_FINALIZED => JrnState::Finalized,
        STATE_PENDING => JrnState::Pending,
        other => JrnState::Malformed(other),
    }
}

/// Read the configuration record out of a materialised medium.
pub fn cfg_value(medium: &[u8], sector: usize) -> [u8; CFG_LEN] {
    let off = (LBA_CFG as usize) * sector;
    let mut v = [0u8; CFG_LEN];
    v.copy_from_slice(&medium[off..off + CFG_LEN]);
    v
}

/// Read the pre-state field out of a journal record.
pub fn jrn_old(medium: &[u8], sector: usize) -> [u8; CFG_LEN] {
    let off = (LBA_JRN as usize) * sector;
    let mut v = [0u8; CFG_LEN];
    v.copy_from_slice(&medium[off..off + CFG_LEN]);
    v
}

/// The recovery function, exactly as `broker_recover` implements it.
pub fn recover(medium: &[u8], sector: usize) -> Recovery {
    let cfg = cfg_value(medium, sector);
    match jrn_state(medium, sector) {
        JrnState::Absent | JrnState::Finalized => Recovery::Clean(cfg),
        JrnState::Pending => {
            let off = (LBA_JRN as usize) * sector;
            let mut old = [0u8; CFG_LEN];
            old.copy_from_slice(&medium[off..off + CFG_LEN]);
            Recovery::RolledBack(old)
        }
        JrnState::Malformed(b) => Recovery::Refused(b),
    }
}

/// The commit protocol, staged onto a [`CacheModel`].
pub struct Protocol {
    model: CacheModel,
    old: [u8; CFG_LEN],
    new: [u8; CFG_LEN],
    /// The device has no flush at all (`SyncError::Unsupported`). A barrier
    /// attempt then persists nothing — permanently, because there is no
    /// mechanism that could ever persist it. Distinct from "a barrier that
    /// failed": this one cannot succeed on a retry.
    barriers_refused: bool,
}

impl Protocol {
    /// A medium on which `old` is the configuration and the journal is a
    /// finalized tombstone **carrying an earlier transaction's pre-state**.
    ///
    /// That detail is not decoration: it is what a real post-commit medium
    /// looks like (the tombstone records the pre-state of the transaction that
    /// wrote it, which is not the current value), and it is what makes a stale
    /// tombstone distinguishable from this transaction's finalize.
    pub fn clean(old: [u8; CFG_LEN], new: [u8; CFG_LEN]) -> Self {
        const PREV: [u8; CFG_LEN] = [0x00; CFG_LEN];
        let mut model = CacheModel::new(2, SECTOR, FILL);
        model.write(LBA_CFG, &sector_with(&old)).unwrap();
        model
            .write(LBA_JRN, &jrn_sector(&PREV, 0, STATE_FINALIZED))
            .unwrap();
        model.flush();
        Self {
            model,
            old,
            new,
            barriers_refused: false,
        }
    }

    /// A medium on which `old` is the configuration and **the journal has never
    /// been written** — every byte of its sector is still [`FILL`].
    ///
    /// This is a different initial state from [`Self::clean`], and the
    /// difference is observable rather than cosmetic. `clean` models a medium
    /// that has committed at least once, so its journal holds a stale finalized
    /// tombstone; a *fresh* volume holds no record at all. Recovery treats the
    /// two identically — both read as [`JrnState::Absent`] or
    /// [`JrnState::Finalized`], and both decide [`Recovery::Clean`] — but a
    /// boundary that stops *before* the record's barrier is reached can leave
    /// either one behind, so an oracle that can only express the tombstone
    /// cannot enumerate what a real fresh-volume run may observe.
    ///
    /// That distinction is exactly what the boundary contract has to state: at
    /// boundary (a) the record's 40 bytes have been issued and nothing has
    /// confirmed them, so "no record" and "a pending record" are both legal,
    /// and a runner that assumed either one would be reading its own
    /// assumption rather than the medium.
    pub fn absent_journal(old: [u8; CFG_LEN], new: [u8; CFG_LEN]) -> Self {
        let mut model = CacheModel::new(2, SECTOR, FILL);
        model.write(LBA_CFG, &sector_with(&old)).unwrap();
        model.flush();
        Self {
            model,
            old,
            new,
            barriers_refused: false,
        }
    }

    /// A device that offers no flush: every barrier attempt persists nothing.
    ///
    /// This is the `SyncError::Unsupported` state of the implemented stack, and
    /// it is the reason the layers above map that answer to their own
    /// "durability cannot be claimed" error rather than to success or to an
    /// I/O fault. See the tests: **neither invariant is satisfiable here**, so
    /// running the protocol on such a device and reporting `Done` would be a
    /// false success claim no ordering can repair.
    pub fn device_without_flush(old: [u8; CFG_LEN], new: [u8; CFG_LEN]) -> Self {
        let mut p = Self::clean(old, new);
        p.barriers_refused = true;
        p
    }

    /// The protocol as a **reboot** leaves it: the model's medium *is*
    /// `medium`, and its cache is empty.
    ///
    /// Recovery after a crash must be run against this, not against the
    /// pre-crash model. The pre-crash model still holds the interrupted
    /// transaction's un-persisted writes in its cache, so applying recovery's
    /// writes to it and then enumerating outcomes can surface a medium the
    /// rebooted device cannot produce — an outcome set that is too *large*,
    /// which is the direction that produces false alarms, and (worse) it can
    /// make a test assert a property of a state that never existed.
    pub fn resumed_from(medium: &[u8], old: [u8; CFG_LEN], new: [u8; CFG_LEN]) -> Self {
        let mut model = CacheModel::new(2, SECTOR, FILL);
        model.write(LBA_CFG, &medium[..SECTOR]).unwrap();
        model.write(LBA_JRN, &medium[SECTOR..2 * SECTOR]).unwrap();
        // The medium is the medium: nothing is in flight after a reboot.
        model.flush();
        Self {
            model,
            old,
            new,
            barriers_refused: false,
        }
    }

    pub fn model(&self) -> &CacheModel {
        &self.model
    }

    /// Whether this protocol is running against a device that cannot flush.
    pub fn has_no_flush(&self) -> bool {
        self.barriers_refused
    }

    /// The digest the real `journal_write` computes over the new value. Kept so
    /// the modelled record has the same shape; note that recovery never reads
    /// it (see the module tests).
    pub fn digest(value: &[u8; CFG_LEN]) -> u32 {
        let mut h: u32 = 0x811c_9dc5;
        for &b in value {
            h ^= u32::from(b);
            h = h.wrapping_mul(0x0100_0193);
        }
        h
    }

    /// Step 1: stage the pending record.
    pub fn prepare(&mut self) -> Result<(), ModelError> {
        let rec = jrn_sector(&self.old, Self::digest(&self.new), STATE_PENDING);
        self.model.write(LBA_JRN, &rec)
    }

    /// Step 2 / 6: the barrier. Persists everything staged so far.
    ///
    /// On a device without a flush this persists **nothing**, and does so every
    /// time. That is the point: `Unsupported` is not a transient condition, so
    /// a retry cannot rescue it and the protocol must not be run at all.
    pub fn flush(&mut self) {
        if self.barriers_refused {
            return;
        }
        self.model.flush();
    }

    /// Whether this barrier persisted anything — i.e. whether the caller may
    /// treat the step it guards as durable.
    pub fn barrier_happened(&self) -> bool {
        !self.barriers_refused
    }

    /// Step 3: stage the configuration mutation.
    pub fn mutate(&mut self) -> Result<(), ModelError> {
        self.model.write(LBA_CFG, &sector_with(&self.new))
    }

    /// Step 5: stage the finalize (a tombstone overwriting the pending record).
    pub fn finalize(&mut self) -> Result<(), ModelError> {
        let rec = jrn_sector(&self.old, 0, STATE_FINALIZED);
        self.model.write(LBA_JRN, &rec)
    }

    /// Every configuration value recovery could leave behind, over all media a
    /// power cut can produce right now.
    pub fn recoverable_configs(&self) -> Result<Vec<Option<[u8; CFG_LEN]>>, ModelError> {
        let mut out = Vec::new();
        for mask in 0..self.model.outcome_count()? {
            let medium = self.model.materialize(mask)?;
            out.push(recover(&medium, SECTOR).config());
        }
        Ok(out)
    }

    /// **INV-1.** The first outcome in which recovery would leave the *new*
    /// configuration while the journal does not durably record `state == 0`
    /// **carrying this transaction's pre-state**.
    ///
    /// Both halves are required. `state == 0` alone is satisfied by a stale
    /// tombstone left by an earlier commit, which is exactly the medium a lost
    /// pending record leaves behind.
    ///
    /// `None` means the invariant holds. `Some(mask)` is the witness.
    pub fn commit_implies_record(&self) -> Result<Option<u64>, ModelError> {
        for mask in 0..self.model.outcome_count()? {
            let medium = self.model.materialize(mask)?;
            let recovered = recover(&medium, SECTOR);
            if recovered.config() == Some(self.new)
                && !(jrn_state(&medium, SECTOR) == JrnState::Finalized
                    && jrn_old(&medium, SECTOR) == self.old)
            {
                return Ok(Some(mask));
            }
        }
        Ok(None)
    }

    /// **INV-2.** If `acked`, the first outcome in which recovery would *not*
    /// leave the new configuration — i.e. an acknowledged mutation that a later
    /// boot rolls back.
    ///
    /// If `!acked`, the requirement is INV-1 instead, so this returns `None`.
    pub fn acknowledged_not_rolled_back(&self, acked: bool) -> Result<Option<u64>, ModelError> {
        if !acked {
            return Ok(None);
        }
        for mask in 0..self.model.outcome_count()? {
            let medium = self.model.materialize(mask)?;
            if recover(&medium, SECTOR).config() != Some(self.new) {
                return Ok(Some(mask));
            }
        }
        Ok(None)
    }

    /// Whether any reachable outcome leaves a *pending* record — the state the
    /// earlier specification wrongly treated as a violation.
    pub fn pending_is_reachable(&self) -> Result<bool, ModelError> {
        for mask in 0..self.model.outcome_count()? {
            let medium = self.model.materialize(mask)?;
            if jrn_state(&medium, SECTOR) == JrnState::Pending {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Apply recovery's own writes to the model: restore `old` into the
    /// configuration, then finalize. Both are staged; the caller flushes.
    pub fn apply_recovery_writes(&mut self, medium: &[u8]) -> Result<Recovery, ModelError> {
        let outcome = recover(medium, SECTOR);
        if let Recovery::RolledBack(old) = outcome {
            self.model.write(LBA_CFG, &sector_with(&old))?;
            let rec = jrn_sector(&old, 0, STATE_FINALIZED);
            self.model.write(LBA_JRN, &rec)?;
        }
        Ok(outcome)
    }
}

fn sector_with(rec: &[u8; CFG_LEN]) -> Vec<u8> {
    let mut s = vec![FILL; SECTOR];
    s[..CFG_LEN].copy_from_slice(rec);
    s
}

fn jrn_sector(old: &[u8; CFG_LEN], digest: u32, state: u8) -> Vec<u8> {
    let mut s = vec![FILL; SECTOR];
    s[..CFG_LEN].copy_from_slice(old);
    s[CFG_LEN..CFG_LEN + 4].copy_from_slice(&digest.to_le_bytes());
    s[CFG_LEN + 4] = state;
    // 32 bytes of previous value + a 4-byte digest + a 1-byte state = 37 bytes,
    // padded to 40. The state byte sits at offset 36, matching `j[36] = state`.
    debug_assert!(JRN_LEN >= CFG_LEN + 5);
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    const OLD: [u8; CFG_LEN] = [b'a'; CFG_LEN];
    const NEW: [u8; CFG_LEN] = [b'b'; CFG_LEN];

    fn proto() -> Protocol {
        Protocol::clean(OLD, NEW)
    }

    /// The happy path, with both barriers: both invariants hold, and recovery
    /// on every reachable medium leaves the new configuration.
    #[test]
    fn correct_barriers_hold_both_invariants() {
        let mut p = proto();
        p.prepare().unwrap();
        p.flush(); // BARRIER 1
        p.mutate().unwrap();
        p.finalize().unwrap();
        p.flush(); // BARRIER 2

        assert_eq!(p.commit_implies_record().unwrap(), None, "INV-1");
        assert_eq!(p.acknowledged_not_rolled_back(true).unwrap(), None, "INV-2");
        for cfg in p.recoverable_configs().unwrap() {
            assert_eq!(
                cfg,
                Some(NEW),
                "every outcome must recover to the new value"
            );
        }
    }

    /// **Negative control 1.** Drop BARRIER 1 and interrupt between the
    /// mutation and the finalize. The mutation can land while the pending
    /// record does not, leaving a committed-looking configuration that nothing
    /// on the medium explains.
    #[test]
    fn missing_prepare_barrier_admits_a_committed_config_with_no_record() {
        let mut p = proto();
        p.prepare().unwrap();
        // BARRIER 1 omitted — this is the defect.
        p.mutate().unwrap();
        // interrupted here

        let witness = p
            .commit_implies_record()
            .unwrap()
            .expect("INV-1 must be violated without BARRIER 1");
        let medium = p.model().materialize(witness).unwrap();
        assert_eq!(recover(&medium, SECTOR).config(), Some(NEW));
        // The journal evidence for this transaction is missing: either no
        // record, or a stale tombstone carrying a *different* pre-state.
        assert!(
            jrn_state(&medium, SECTOR) != JrnState::Finalized || jrn_old(&medium, SECTOR) != OLD,
            "the config reads as new with no record of this transaction behind it"
        );

        // The same sequence *with* the barrier holds.
        let mut q = proto();
        q.prepare().unwrap();
        q.flush(); // BARRIER 1
        q.mutate().unwrap();
        assert_eq!(q.commit_implies_record().unwrap(), None);
    }

    /// **Negative control 2.** Drop BARRIER 2 and acknowledge. The finalize can
    /// be lost while the acknowledgement still goes out, so a later boot rolls
    /// back a mutation the caller was told had succeeded.
    #[test]
    fn missing_finalize_barrier_admits_an_acknowledged_rollback() {
        let mut p = proto();
        p.prepare().unwrap();
        p.flush(); // BARRIER 1
        p.mutate().unwrap();
        p.finalize().unwrap();
        // BARRIER 2 omitted — this is the defect.

        let witness = p
            .acknowledged_not_rolled_back(true)
            .unwrap()
            .expect("INV-2 must be violated without BARRIER 2");
        let medium = p.model().materialize(witness).unwrap();
        assert_eq!(
            recover(&medium, SECTOR).config(),
            Some(OLD),
            "an acknowledged mutation is rolled back"
        );
        assert_eq!(jrn_state(&medium, SECTOR), JrnState::Pending);

        // The same sequence *with* the barrier holds.
        let mut q = proto();
        q.prepare().unwrap();
        q.flush();
        q.mutate().unwrap();
        q.finalize().unwrap();
        q.flush(); // BARRIER 2
        assert_eq!(q.acknowledged_not_rolled_back(true).unwrap(), None);
    }

    /// The refutation of the earlier specification. A pending record is a
    /// **legitimate** state — the expected result of an interruption — and
    /// recovery's job is to roll it back. "Prepare implies finalize" would
    /// forbid exactly this.
    #[test]
    fn a_pending_record_is_a_legitimate_state_not_a_violation() {
        let mut p = proto();
        p.prepare().unwrap();
        p.flush(); // the pending record is now durable
        p.mutate().unwrap();
        // interrupted before the finalize

        assert!(
            p.pending_is_reachable().unwrap(),
            "a pending record is reachable and must be"
        );
        // Recovery does the right thing with it: roll back, and never leave a
        // half-applied configuration.
        for cfg in p.recoverable_configs().unwrap() {
            assert_eq!(
                cfg,
                Some(OLD),
                "a durable pending record must roll the mutation back"
            );
        }
        // And INV-1 still holds — the *pending* record is the explanation.
        assert_eq!(p.commit_implies_record().unwrap(), None);
    }

    /// A failed finalize flush guarantees nothing, so the broker must withhold
    /// the acknowledgement. If it acknowledges anyway, INV-2 breaks; the
    /// withholding is what keeps the protocol honest.
    #[test]
    fn a_failed_finalize_flush_must_withhold_the_acknowledgement() {
        let mut p = proto();
        p.prepare().unwrap();
        p.flush();
        p.mutate().unwrap();
        p.finalize().unwrap();
        // The finalize's flush FAILED: modelled as "it did not persist", which
        // is the weaker of the two possible readings and therefore the safe one.

        assert!(
            p.acknowledged_not_rolled_back(true).unwrap().is_some(),
            "acknowledging after a failed flush is not honest"
        );
        assert_eq!(
            p.acknowledged_not_rolled_back(false).unwrap(),
            None,
            "withholding the acknowledgement is consistent"
        );
        assert_eq!(
            p.commit_implies_record().unwrap(),
            None,
            "INV-1 is unaffected by the failed flush"
        );
    }

    /// Recovery's own writes must themselves be durable, and re-running
    /// recovery must be idempotent: the second pass sees a finalized record and
    /// leaves the configuration alone.
    #[test]
    fn recovery_is_idempotent_and_survives_a_second_interruption() {
        let mut p = proto();
        p.prepare().unwrap();
        p.flush();
        p.mutate().unwrap();
        // interrupted before the finalize

        let medium = p.model().materialize(0).unwrap(); // nothing further landed
        assert_eq!(recover(&medium, SECTOR), Recovery::RolledBack(OLD));

        // Recovery writes the restore + finalize, then flushes.
        p.apply_recovery_writes(&medium).unwrap();
        p.flush();

        for cfg in p.recoverable_configs().unwrap() {
            assert_eq!(cfg, Some(OLD));
        }
        // Second pass: nothing left to do.
        let after = p.model().materialize(0).unwrap();
        assert_eq!(recover(&after, SECTOR), Recovery::Clean(OLD));
    }

    /// A malformed state byte is refused, not guessed — the same discipline
    /// `broker_recover` applies when it exits non-zero.
    #[test]
    fn a_malformed_record_is_refused_not_guessed() {
        // Two sectors: the medium must hold both the JRN and the CFG record.
        let mut medium = vec![FILL; SECTOR * 2];
        medium[..CFG_LEN].copy_from_slice(&OLD);
        medium[36] = 7; // neither 0, 1, nor the absent sentinel
        assert_eq!(jrn_state(&medium, SECTOR), JrnState::Malformed(7));
        assert_eq!(recover(&medium, SECTOR), Recovery::Refused(7));
        assert_eq!(recover(&medium, SECTOR).config(), None);
    }

    /// The witnesses are deterministic, so they can be cited exactly rather
    /// than described. Bit `i` of a mask is the `i`-th staged write in issue
    /// order, and a mask names one medium a power cut can produce.
    #[test]
    fn the_negative_control_witnesses_are_exact() {
        // BARRIER 1 omitted: staged writes are [0] = JRN pending, [1] = CFG new.
        // The witness is mask 2 — the CFG write landed, the pending record did
        // not — so the config reads as new over a stale tombstone.
        let mut p = proto();
        p.prepare().unwrap();
        p.mutate().unwrap();
        let w1 = p.commit_implies_record().unwrap().expect("INV-1 witness");
        assert_eq!(w1, 2, "INV-1 witness");
        let m = p.model().materialize(w1).unwrap();
        assert_eq!(
            jrn_state(&m, SECTOR),
            JrnState::Finalized,
            "stale tombstone"
        );
        assert_eq!(cfg_value(&m, SECTOR), NEW);
        assert_eq!(recover(&m, SECTOR).config(), Some(NEW));

        // BARRIER 2 omitted: staged writes are [0] = CFG new, [1] = JRN
        // finalize. The witness is mask 0 — neither landed — so the durable
        // pending record still rolls the acknowledged mutation back.
        let mut q = proto();
        q.prepare().unwrap();
        q.flush();
        q.mutate().unwrap();
        q.finalize().unwrap();
        let w2 = q
            .acknowledged_not_rolled_back(true)
            .unwrap()
            .expect("INV-2 witness");
        assert_eq!(w2, 0, "INV-2 witness");
        let m = q.model().materialize(w2).unwrap();
        assert_eq!(jrn_state(&m, SECTOR), JrnState::Pending);
        assert_eq!(recover(&m, SECTOR), Recovery::RolledBack(OLD));
    }

    /// The digest is written but never read by recovery. Recorded here so the
    /// field is not mistaken for a checked value.
    #[test]
    fn recovery_ignores_the_digest_field() {
        let mut p = proto();
        p.prepare().unwrap();
        p.flush();
        let medium = p.model().materialize(0).unwrap();
        let recovered = recover(&medium, SECTOR);
        assert_eq!(recovered, Recovery::RolledBack(OLD));

        // Corrupt the digest: recovery's decision is unchanged, because it
        // always rolls back a pending record rather than checking the digest.
        let mut tampered = medium.clone();
        tampered[CFG_LEN] ^= 0xFF;
        assert_eq!(recover(&tampered, SECTOR), recovered);
    }

    /// **The in-place finalize, tested rather than asserted.**
    ///
    /// An earlier prose claim in this lane said that when the finalize's flush
    /// fails, "the pending record remains, so recovery rolls back". That is not
    /// guaranteed and it is not what the medium can hold. The finalize writes
    /// bytes 0..40 of **the same sector** the prepare wrote, so the two records
    /// are not two facts that can both survive: the sector holds whichever of
    /// them landed last.
    ///
    /// This test enumerates the reachable media after a failed BARRIER 2 and
    /// states exactly what each one recovers to, instead of asserting the
    /// comfortable half.
    #[test]
    fn a_failed_finalize_barrier_does_not_guarantee_the_pending_record_survives() {
        let mut p = proto();
        p.prepare().unwrap();
        p.flush(); // BARRIER 1 — the pending record is durable
        p.mutate().unwrap();
        p.finalize().unwrap(); // overwrites the pending record in place
                               // BARRIER 2 fails: modelled as "it did not persist" (assumption 5).

        // Every medium a power cut can leave right now. Two independent
        // things can be lost -- the finalize and the mutation -- so the
        // medium set is the cross product, not a single axis.
        let mut seen_pending = false;
        let mut seen_finalized = false;
        let mut seen_finalized_over_new = false;
        for mask in 0..p.model().outcome_count().unwrap() {
            let medium = p.model().materialize(mask).unwrap();
            let cfg = cfg_value(&medium, SECTOR);
            match jrn_state(&medium, SECTOR) {
                JrnState::Pending => {
                    seen_pending = true;
                    assert_eq!(
                        recover(&medium, SECTOR),
                        Recovery::RolledBack(OLD),
                        "a surviving pending record rolls the mutation back"
                    );
                }
                JrnState::Finalized => {
                    seen_finalized = true;
                    // The pending record is GONE -- overwritten in place by the
                    // finalize that the failed barrier did not persist. The
                    // earlier claim that it "remains" is false for this medium.
                    assert_eq!(jrn_old(&medium, SECTOR), OLD);
                    // A finalized tombstone means recovery trusts whatever the
                    // configuration says, so the outcome depends on whether the
                    // *mutation* landed -- which is a separate write.
                    assert_eq!(recover(&medium, SECTOR).config(), Some(cfg));
                    if cfg == NEW {
                        seen_finalized_over_new = true;
                    }
                }
                other => panic!("unexpected journal state after finalize: {other:?}"),
            }
        }
        assert!(
            seen_finalized,
            "the finalize can land on the medium even though its barrier failed"
        );
        assert!(
            seen_pending,
            "the finalize can equally be lost, leaving the pending record"
        );
        assert!(
            seen_finalized_over_new,
            "there is a medium where the mutation is durable with no pending \
             record left to roll it back"
        );

        // Every reachable medium is *safe*, and they are safe for the same
        // reason: the broker withheld the acknowledgement. Nothing here claims
        // the mutation was durable, so no outcome contradicts the report. In
        // particular the last one -- a durable mutation reported as failed --
        // is the benign direction: the caller retries, and a `Set` of the same
        // value is idempotent.
        assert_eq!(
            p.acknowledged_not_rolled_back(false).unwrap(),
            None,
            "withholding the acknowledgement is consistent with every reachable medium"
        );
        // Acknowledging anyway is the defect: the pending-record medium rolls
        // back a mutation the caller was told had succeeded.
        assert!(
            p.acknowledged_not_rolled_back(true).unwrap().is_some(),
            "acknowledging after a failed finalize barrier is a false success claim"
        );
    }

    /// The two records live in one sector, so they are mutually exclusive on
    /// the medium. This is the structural fact behind the test above: there is
    /// no reachable medium in which *both* the pending record and the finalize
    /// are present, which is why "the pending record remains" cannot be relied
    /// on.
    #[test]
    fn the_pending_record_and_the_finalize_cannot_both_survive() {
        let mut p = proto();
        p.prepare().unwrap();
        p.flush();
        p.finalize().unwrap();
        // BARRIER 2 fails.
        for mask in 0..p.model().outcome_count().unwrap() {
            let medium = p.model().materialize(mask).unwrap();
            // The state byte at offset 36 is a single value, so it is either
            // pending or finalized -- never both.
            assert!(
                matches!(
                    jrn_state(&medium, SECTOR),
                    JrnState::Pending | JrnState::Finalized
                ),
                "exactly one of the two in-place records is on the medium"
            );
        }
    }

    /// The same failure, one step earlier: a failed BARRIER 1 leaves the
    /// *mutation* free to land with no pending record behind it, which is what
    /// INV-1 forbids. Stated here in the same shape as the finalize case so the
    /// two are read together.
    #[test]
    fn a_failed_prepare_barrier_leaves_a_mutation_with_no_record() {
        let mut p = proto();
        p.prepare().unwrap();
        // BARRIER 1 fails: the pending record is not known to be durable.
        p.mutate().unwrap();
        let witness = p.commit_implies_record().unwrap().expect("INV-1 witness");
        let medium = p.model().materialize(witness).unwrap();
        assert_eq!(cfg_value(&medium, SECTOR), NEW, "the mutation landed");
        assert!(
            !(jrn_state(&medium, SECTOR) == JrnState::Finalized && jrn_old(&medium, SECTOR) == OLD),
            "and no record of this transaction explains it"
        );
        // The mutation landed without a rollback record: recovery leaves the
        // new value and can neither undo nor explain it.
        assert_eq!(recover(&medium, SECTOR).config(), Some(NEW));
    }

    /// **`Unsupported` is not a failed barrier; it is a missing one.**
    ///
    /// The implemented stack answers `SyncError::Unsupported` when the device
    /// never offered `VIRTIO_BLK_F_FLUSH`. The model must not treat that as a
    /// slow or unlucky barrier, because there is nothing to retry: no ordering
    /// of writes can make the protocol correct on a device that cannot persist
    /// anything.
    ///
    /// So the result is not "the invariants nearly hold". **Neither holds**, and
    /// this test produces both witnesses. That is exactly why `fatfs` maps it
    /// to `VfsError::Unsupported` and `fileio` to
    /// `CloseOutcome::Unsupported`/`FileCmdError::FlushUnsupported`, rather
    /// than to `Ok` or to an I/O fault: the layers above must refuse, not
    /// report success and not report a transient error the caller should retry.
    #[test]
    fn a_device_without_a_flush_cannot_satisfy_either_invariant() {
        let mut p = Protocol::device_without_flush(OLD, NEW);
        assert!(p.has_no_flush());
        assert!(!p.barrier_happened());

        p.prepare().unwrap();
        p.flush(); // refused: there is no flush to run
        p.mutate().unwrap();
        p.finalize().unwrap();
        p.flush(); // refused again — and it would be refused forever

        // INV-1 fails: the mutation can be durable with nothing recording it.
        let w1 = p
            .commit_implies_record()
            .unwrap()
            .expect("INV-1 must be unsatisfiable without a flush");
        let m1 = p.model().materialize(w1).unwrap();
        assert_eq!(cfg_value(&m1, SECTOR), NEW, "the mutation landed");
        assert!(
            jrn_state(&m1, SECTOR) != JrnState::Finalized || jrn_old(&m1, SECTOR) != OLD,
            "and no record of this transaction explains it"
        );

        // INV-2 fails too: acknowledging is a false success claim.
        let w2 = p
            .acknowledged_not_rolled_back(true)
            .unwrap()
            .expect("INV-2 must be unsatisfiable without a flush");
        let m2 = p.model().materialize(w2).unwrap();
        assert_ne!(recover(&m2, SECTOR).config(), Some(NEW));

        // The honest report — withholding the acknowledgement — is consistent
        // with every medium. Refusing is always safe; claiming is not.
        assert_eq!(p.acknowledged_not_rolled_back(false).unwrap(), None);

        // The same sequence on a device that *can* flush holds both.
        let mut q = proto();
        q.prepare().unwrap();
        q.flush();
        q.mutate().unwrap();
        q.finalize().unwrap();
        q.flush();
        assert_eq!(q.commit_implies_record().unwrap(), None);
        assert_eq!(q.acknowledged_not_rolled_back(true).unwrap(), None);
    }

    /// **A failed barrier is strictly weaker than a completed one.**
    ///
    /// This is the conservative-reading claim, made checkable. The implemented
    /// stack distinguishes `DeviceError`, `Timeout`, `Reset`, `Busy` and
    /// `Exhausted`, but from the durability standpoint they are one thing: the
    /// barrier did not happen. Modelling that as "do not flush" is not an
    /// approximation — it admits *every* partial landing, including the one a
    /// timeout specifically admits (the device's cache was mid-write-back when
    /// power was cut).
    ///
    /// The superset relation below is the whole content of "treat uncertainty
    /// conservatively": the refused barrier's outcome set contains everything
    /// the completed one permits, and strictly more.
    #[test]
    fn a_failed_barrier_is_strictly_weaker_than_a_completed_one() {
        use std::collections::BTreeSet;

        let outcomes = |p: &Protocol| -> BTreeSet<Vec<u8>> {
            (0..p.model().outcome_count().unwrap())
                .map(|mask| p.model().materialize(mask).unwrap())
                .collect()
        };

        // Identical staged writes; the only difference is the barrier.
        let mut refused = proto();
        refused.prepare().unwrap();
        refused.mutate().unwrap();
        // The barrier was attempted and its outcome never observed, so nothing
        // is known to have persisted.
        let refused_outcomes = outcomes(&refused);

        let mut completed = proto();
        completed.prepare().unwrap();
        completed.mutate().unwrap();
        completed.flush(); // the barrier completed
        let completed_outcomes = outcomes(&completed);

        assert_eq!(
            completed_outcomes.len(),
            1,
            "a completed barrier is a guarantee, not a range"
        );
        assert!(
            refused_outcomes.is_superset(&completed_outcomes),
            "the refused barrier admits everything the completed one does"
        );
        assert!(
            refused_outcomes.len() > 1,
            "and strictly more: {} outcomes, not one",
            refused_outcomes.len()
        );

        // The extra outcomes are exactly the partial landings, so a caller
        // that treated a failed barrier as a completed one would be reading a
        // range as a guarantee.
        assert!(
            refused.commit_implies_record().unwrap().is_some(),
            "INV-1 is not a property of a range of outcomes"
        );
    }

    /// **The sector-atomicity assumption, pinned as a test rather than prose.**
    ///
    /// The model can only express whole-sector writes, so a torn record has no
    /// representation at all — which is the assumption, stated as a limit
    /// rather than hidden.
    ///
    /// The test then builds the torn medium by hand and shows what the
    /// assumption is load-bearing *for*: recovery would roll the configuration
    /// back to a value that was never any transaction's pre-state. No barrier
    /// in this protocol prevents that, because no barrier can make a sector
    /// write atomic; only the device's atomicity guarantee can. This is the
    /// precise boundary of what the model proves.
    #[test]
    fn a_torn_record_is_outside_the_model_and_would_defeat_every_barrier() {
        // The model cannot stage a partial-sector write, so it cannot produce
        // a torn record even by accident.
        let mut m = CacheModel::new(2, SECTOR, FILL);
        assert_eq!(
            m.write(LBA_JRN, &[0u8; JRN_LEN]),
            Err(ModelError::BadLength),
            "a torn record cannot be staged, so it cannot be enumerated"
        );

        // Build one by hand: a pending state byte over an `old` field that no
        // transaction on this medium ever wrote.
        let foreign = [b'z'; CFG_LEN];
        let mut medium = vec![FILL; SECTOR * 2];
        medium[..CFG_LEN].copy_from_slice(&foreign);
        medium[36] = STATE_PENDING;
        medium[SECTOR..SECTOR + CFG_LEN].copy_from_slice(&NEW);

        // Recovery acts on it and rolls back to a value that never existed.
        assert_eq!(recover(&medium, SECTOR), Recovery::RolledBack(foreign));
        assert_ne!(foreign, OLD, "not this transaction's pre-state");
        assert_ne!(foreign, NEW, "and not the new value either");

        // Every medium the model *can* produce has the state byte and the
        // `old` field coming from the same record, which is why the assumption
        // is the only thing standing between recovery and this outcome.
        let mut p = proto();
        p.prepare().unwrap();
        p.flush();
        p.finalize().unwrap();
        p.flush();
        for mask in 0..p.model().outcome_count().unwrap() {
            let produced = p.model().materialize(mask).unwrap();
            assert_ne!(
                recover(&produced, SECTOR),
                Recovery::RolledBack(foreign),
                "no modelled medium rolls back to a fabricated pre-state"
            );
        }
    }

    /// **Recovery is itself a transaction, so it must survive being
    /// interrupted — and a reboot must be modelled as a reboot.**
    ///
    /// Two things are checked that the earlier idempotence test could not:
    ///
    /// 1. Recovery runs against a **medium**, not against the pre-crash model.
    ///    The pre-crash model still holds the interrupted transaction's
    ///    un-persisted writes in its cache; a rebooted device has no cache. The
    ///    distinction is not cosmetic — enumerating outcomes from the stale
    ///    model would include media the reboot cannot produce.
    /// 2. Interrupting recovery *itself* (its restore and finalize staged, its
    ///    barrier not reached) leaves every reachable medium safe: recovery
    ///    always decides, and never resurrects the unacknowledged mutation.
    #[test]
    fn an_interrupted_recovery_is_itself_recoverable_and_idempotent() {
        // Crash between the mutation and the finalize.
        let mut p = proto();
        p.prepare().unwrap();
        p.flush(); // BARRIER 1 — the pending record is durable
        p.mutate().unwrap();
        let crashed = p.model().materialize(0).unwrap();
        assert_eq!(recover(&crashed, SECTOR), Recovery::RolledBack(OLD));
        assert!(
            p.model().cached_writes() > 0,
            "the pre-crash model still holds the interrupted mutation"
        );

        // Reboot: the cache is gone, the medium is what survived.
        let mut r = Protocol::resumed_from(&crashed, OLD, NEW);
        assert_eq!(
            r.model().cached_writes(),
            0,
            "a reboot leaves nothing in flight"
        );

        // Recovery stages its restore + finalize, then is interrupted before
        // its own barrier. Every subset of those two writes is reachable.
        assert_eq!(
            r.apply_recovery_writes(&crashed).unwrap(),
            Recovery::RolledBack(OLD)
        );
        let n = r.model().outcome_count().unwrap();
        assert!(n > 1, "the interrupted recovery really is a range");
        for mask in 0..n {
            let medium = r.model().materialize(mask).unwrap();
            let decision = recover(&medium, SECTOR);
            assert_ne!(
                decision.config(),
                Some(NEW),
                "mask {mask}: an unacknowledged mutation was resurrected"
            );
            assert!(
                decision.config().is_some(),
                "mask {mask}: recovery refused where it could decide"
            );
        }

        // With the barrier, recovery's own writes are a guarantee...
        r.flush();
        for cfg in r.recoverable_configs().unwrap() {
            assert_eq!(cfg, Some(OLD));
        }
        // ...and re-running recovery is a no-op.
        let after = r.model().materialize(0).unwrap();
        assert_eq!(recover(&after, SECTOR), Recovery::Clean(OLD));
    }

    /// **A barrier issued after a reset cannot cover writes issued before it.**
    ///
    /// This is the sharpest consequence of reset-driven recovery, and it is a
    /// *success* witness rather than a failure one, which is what makes it easy
    /// to miss: the barrier below returns normally, and the data it appears to
    /// cover is gone.
    ///
    /// The sequence is the one `BlockPort::flush_blocking` performs when it
    /// answers `Exhausted` with a reset and then re-submits the flush:
    ///
    /// 1. a write is acknowledged by the device and sits in its volatile cache;
    /// 2. the device stops completing flushes, the ring fills, `Exhausted`;
    /// 3. the driver resets the device to reclaim the ring;
    /// 4. the driver re-submits the flush, which completes;
    /// 5. the driver reports `Ok(())`, and the layer above clears its write
    ///    debt.
    ///
    /// If the reset discarded the cache (step 3), the write from step 1 is
    /// **gone**, and step 4's success says only that an empty cache was
    /// synchronized. Reporting `Ok(())` at step 5 is therefore a durability
    /// claim the driver cannot support — and no ordering of flushes repairs it,
    /// because the data was destroyed rather than mis-ordered.
    ///
    /// The driver cannot tell the two reset readings apart, so the honest
    /// conclusion is the weaker one: durability of everything written before
    /// the reset is **unproven**. `tools/cache-model` cannot fix the interface;
    /// what it can do is make the claim falsifiable, which is this test.
    #[test]
    fn a_barrier_after_a_cache_discarding_reset_covers_nothing_before_it() {
        // 1. An acknowledged write, still in the device's volatile cache.
        let mut m = CacheModel::new(2, SECTOR, FILL);
        m.write(LBA_CFG, &sector_with(&NEW)).unwrap();
        assert!(!m.is_durable(LBA_CFG), "acknowledged is not durable");
        assert_eq!(m.cached_writes(), 1);

        // 2. The device stops answering flushes. Nothing is persisted, so the
        //    write is still only a candidate.
        assert!(!m.is_durable(LBA_CFG));

        // 3. The reset. Under the destructive reading the cache is dropped.
        m.reset_discarding_cache();
        assert_eq!(m.cached_writes(), 0);

        // 4. The re-submitted barrier completes. It is honest about what it
        //    did: it synchronized a cache that no longer held the write.
        m.flush();
        assert!(
            m.is_durable(LBA_CFG),
            "the barrier really is a guarantee -- about the cache it synchronized"
        );

        // 5. And this is the witness: `flush` returned, `is_durable` is true,
        //    and the value the caller wrote is not on the medium. A durability
        //    claim read off that success would be false.
        assert_eq!(
            m.persisted(LBA_CFG),
            vec![FILL; SECTOR],
            "the acknowledged write is gone, not merely unflushed"
        );

        // The preserving reading is the other branch of the same ambiguity, and
        // it is indistinguishable from this one at the driver's interface. A
        // test that asserted the write survived would be asserting device
        // behaviour, not driver behaviour.
        let mut kept = CacheModel::new(2, SECTOR, FILL);
        kept.write(LBA_CFG, &sector_with(&NEW)).unwrap();
        kept.reset_preserving_cache();
        kept.flush();
        assert_eq!(
            kept.persisted(LBA_CFG),
            sector_with(&NEW),
            "under the preserving reading the barrier does cover the write"
        );
    }

    // -----------------------------------------------------------------
    // The boundary oracle
    // -----------------------------------------------------------------

    /// The observed state byte of a medium, as the guest's `journal_state()`
    /// reports it: `None` when there is no 40-byte record, otherwise the byte.
    fn observed_state(medium: &[u8]) -> Option<u8> {
        match jrn_state(medium, SECTOR) {
            JrnState::Absent => None,
            JrnState::Finalized => Some(STATE_FINALIZED),
            JrnState::Pending => Some(STATE_PENDING),
            JrnState::Malformed(b) => Some(b),
        }
    }

    /// Every `(observed state byte, configuration)` a power cut can leave
    /// behind from where the protocol now stands.
    fn legal_persisted_states(p: &Protocol) -> BTreeSet<(Option<u8>, [u8; CFG_LEN])> {
        let mut out = BTreeSet::new();
        for mask in 0..p.model().outcome_count().unwrap() {
            let medium = p.model().materialize(mask).unwrap();
            out.insert((observed_state(&medium), cfg_value(&medium, SECTOR)));
        }
        out
    }

    /// What recovery decides on a medium, as a label. `OLD` is `[b'a'; 32]` and
    /// `NEW` is `[b'b'; 32]`, so the first byte names the value.
    fn decision_label(medium: &[u8]) -> String {
        match recover(medium, SECTOR) {
            Recovery::Clean(c) => format!("clean/{}", char::from(c[0])),
            Recovery::RolledBack(c) => format!("rollback/{}", char::from(c[0])),
            Recovery::Refused(b) => format!("refused/{b}"),
        }
    }

    /// The five boundaries, named as the contract names them.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum B {
        PrepareIssued,
        PrepareConfirmed,
        MutateConfirmed,
        Complete,
        RecoveryIssued,
    }

    /// The journal state a run starts from.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Start {
        /// A fresh volume: the journal has never been written.
        Fresh,
        /// A volume that has committed before: a stale finalized tombstone.
        Committed,
    }

    /// The protocol exactly where the broker stands at each boundary.
    ///
    /// The step sequences are the **broker's**, not the model's shorthand, and
    /// the difference matters in one place: [`Protocol::mutate`] stages the
    /// configuration *without* a barrier, while the broker's mutation goes
    /// through `write_cfg`, which closes the file and therefore flushes. Taking
    /// the unflushed form would make boundary (c) look like a range of
    /// configurations when the real boundary is a single one.
    fn protocol_at(b: B, start: Start) -> Protocol {
        let mut p = match start {
            Start::Fresh => Protocol::absent_journal(OLD, NEW),
            Start::Committed => proto(),
        };
        match b {
            // (a) `journal_write` marks before `handle_close`: the 40 bytes are
            // issued and nothing has confirmed them.
            B::PrepareIssued => p.prepare().unwrap(),
            // (b) the record's barrier has run.
            B::PrepareConfirmed => {
                p.prepare().unwrap();
                p.flush();
            }
            // (c) `write_cfg` = create + write + close, and that close is the
            // mutation's barrier.
            B::MutateConfirmed => {
                p.prepare().unwrap();
                p.flush();
                p.mutate().unwrap();
                p.flush();
            }
            // (d) the finalize and its barrier.
            B::Complete => {
                p.prepare().unwrap();
                p.flush();
                p.mutate().unwrap();
                p.flush();
                p.finalize().unwrap();
                p.flush();
            }
            // (e) recovery: the restore's barrier lives inside `write_cfg`, so
            // it is durable here; the finalize is issued and unconfirmed.
            B::RecoveryIssued => {
                p.prepare().unwrap();
                p.flush();
                p.mutate().unwrap();
                p.flush();
                // `write_cfg(&old)` -- the restore, with its own barrier.
                p.model.write(LBA_CFG, &sector_with(&OLD)).unwrap();
                p.model.flush();
                // `journal_write(.., RecoveryIssued, ..)` -- issued, unconfirmed.
                p.finalize().unwrap();
            }
        }
        p
    }

    /// **The boundary oracle, derived instead of asserted.**
    ///
    /// For each boundary, enumerate every medium a power cut can leave behind
    /// and record what recovery decides on each. A contract's claim about a
    /// boundary *is* this set, so making it executable is what stops the
    /// contract from being a restatement of what its author expected.
    ///
    /// Two of the sets below correct a natural misreading, and both are the kind
    /// a hand-written expectation gets wrong:
    ///
    /// * **at (a) the record may be absent.** The barrier that would confirm it
    ///   is the very close the boundary omits, so "the medium holds a pending
    ///   record" is an assumption that the unconfirmed write landed. On a fresh
    ///   volume the other outcome is an untouched sector; on a volume that has
    ///   committed before it is a stale finalized tombstone. Both are legal, and
    ///   the contract has to say so rather than pick one.
    /// * **at (c) the configuration is the new value, durably.** The broker's
    ///   mutation goes through `write_cfg`, which flushes and is checked before
    ///   the boundary is reached, so "the medium may hold either value" would
    ///   overstate the uncertainty. It is exactly one value.
    ///
    /// What the runner needs from all of this is the last block: recovery's
    /// decision is a function of the **boundary alone** — the same for every
    /// legal medium that boundary can leave behind. A contract that had to
    /// enumerate recovery behaviour per medium would not be a contract.
    #[test]
    fn the_boundary_oracle_is_the_reachable_state_set() {
        // (a) fresh: present or not present, and recovery must cope with both.
        assert_eq!(
            legal_persisted_states(&protocol_at(B::PrepareIssued, Start::Fresh)),
            BTreeSet::from([(None, OLD), (Some(STATE_PENDING), OLD)]),
            "boundary (a) on a fresh volume"
        );
        // (a) after a previous commit: the same uncertainty, expressed as a
        // stale tombstone rather than an untouched sector.
        assert_eq!(
            legal_persisted_states(&protocol_at(B::PrepareIssued, Start::Committed)),
            BTreeSet::from([(Some(STATE_FINALIZED), OLD), (Some(STATE_PENDING), OLD)]),
            "boundary (a) on a volume with a stale tombstone"
        );
        assert!(
            !legal_persisted_states(&protocol_at(B::PrepareIssued, Start::Fresh))
                .iter()
                .all(|(s, _)| *s == Some(STATE_PENDING)),
            "the whole point of (a) is that the record's presence is not knowable"
        );

        // (b) the record's barrier has run, so there is exactly one medium.
        assert_eq!(
            legal_persisted_states(&protocol_at(B::PrepareConfirmed, Start::Fresh)),
            BTreeSet::from([(Some(STATE_PENDING), OLD)]),
            "boundary (b): the record's barrier has run"
        );

        // (c) `write_cfg` flushed, so the mutation is a guarantee.
        assert_eq!(
            legal_persisted_states(&protocol_at(B::MutateConfirmed, Start::Fresh)),
            BTreeSet::from([(Some(STATE_PENDING), NEW)]),
            "boundary (c): the mutation is durable, so the value is not a range"
        );

        // (d) both barriers have run.
        assert_eq!(
            legal_persisted_states(&protocol_at(B::Complete, Start::Fresh)),
            BTreeSet::from([(Some(STATE_FINALIZED), NEW)]),
            "boundary (d): both barriers have run"
        );

        // (e) the restore is durable; the finalize is the unconfirmed write, so
        // the *record* is the range and the *configuration* is not.
        assert_eq!(
            legal_persisted_states(&protocol_at(B::RecoveryIssued, Start::Fresh)),
            BTreeSet::from([(Some(STATE_PENDING), OLD), (Some(STATE_FINALIZED), OLD)]),
            "boundary (e): the record is a range, the configuration is not"
        );

        // The decisions, per boundary. `clean` means the configuration stands;
        // `rollback` means the record's pre-state is restored. Which one a
        // boundary produces is part of the contract, not an implementation
        // detail -- and at (e) both are reachable, which is what makes repeated
        // recovery the thing under test there.
        let decisions = |b: B, start: Start| -> Vec<String> {
            let p = protocol_at(b, start);
            let mut v: Vec<String> = (0..p.model().outcome_count().unwrap())
                .map(|m| decision_label(&p.model().materialize(m).unwrap()))
                .collect();
            v.sort();
            v.dedup();
            v
        };

        assert_eq!(
            decisions(B::PrepareIssued, Start::Fresh),
            ["clean/a", "rollback/a"]
        );
        assert_eq!(
            decisions(B::PrepareIssued, Start::Committed),
            ["clean/a", "rollback/a"],
            "the two initial states differ in what is observed, not in what recovery does"
        );
        assert_eq!(decisions(B::PrepareConfirmed, Start::Fresh), ["rollback/a"]);
        assert_eq!(decisions(B::MutateConfirmed, Start::Fresh), ["rollback/a"]);
        assert_eq!(decisions(B::Complete, Start::Fresh), ["clean/b"]);
        assert_eq!(
            decisions(B::RecoveryIssued, Start::Fresh),
            ["clean/a", "rollback/a"]
        );

        // And the property the runner relies on: never a refusal, and always the
        // boundary's own value -- whatever the medium turned out to be.
        for (b, expected) in [
            (B::PrepareIssued, OLD),
            (B::PrepareConfirmed, OLD),
            (B::MutateConfirmed, OLD),
            (B::Complete, NEW),
            (B::RecoveryIssued, OLD),
        ] {
            for start in [Start::Fresh, Start::Committed] {
                let p = protocol_at(b, start);
                for mask in 0..p.model().outcome_count().unwrap() {
                    let medium = p.model().materialize(mask).unwrap();
                    assert_eq!(
                        recover(&medium, SECTOR).config(),
                        Some(expected),
                        "{b:?}/{start:?} mask {mask}: recovery must decide, and decide {expected:?}"
                    );
                }
            }
        }
    }
}
