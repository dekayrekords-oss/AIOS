//! Pure, host-testable device-memory ledger for GPU-6.
//!
//! One ledger per device, tracking the bytes a card has actually granted
//! (`granted`), the firmware/kernel reserve it must keep (`reserved`) and the
//! bytes that a crashed driver still holds until a reset is acknowledged
//! (`quarantined`). No `crate::` dependencies and no allocator, so
//! `xtask/src/gpu_tests.rs` compiles this exact file and exercises the same
//! arithmetic the kernel enforces. See `docs/research/GPU_MEMORY_QUOTA.md`
//! §4 and §6.

/// Device-memory accounting unit: one 1 MiB big page.
pub const DMEM_UNIT_BYTES: u64 = 1 << 20;

/// Quarantine above this many bytes marks the device `Failed` (§6).
pub const QUARANTINE_LIMIT_BYTES: u64 = 4 * (1 << 30);

/// Denial reason from [`DeviceLedger`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LedgerError {
    /// A zero-byte request has no accounting unit.
    ZeroSize,
    /// Byte count overflows the 1 MiB rounding.
    Overflow,
    /// The request does not fit in `grantable()`.
    ExceedsCap,
    /// Releasing or quarantining more than `granted`.
    OverRelease,
}

/// One device's VRAM accounting. Copyable so a caller can snapshot it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeviceLedger {
    /// Nominal device memory (`GPU_MEMORY_QUOTA.md` §4).
    pub total: u64,
    /// Firmware, page-table and channel reserve the driver must never hand out.
    pub reserved: u64,
    /// Bytes currently granted to live allocations.
    pub granted: u64,
    /// Bytes held by a crashed driver until a reset is acknowledged.
    pub quarantined: u64,
    /// True for a Raphael iGPU, whose VRAM is carved-out host RAM and is also
    /// charged to `pinned_pages`.
    pub host_backed: bool,
}

impl DeviceLedger {
    pub const fn new(total: u64, reserved: u64, host_backed: bool) -> Self {
        Self {
            total,
            reserved,
            granted: 0,
            quarantined: 0,
            host_backed,
        }
    }

    /// Bytes this device can still grant: total minus reserve, live grants and
    /// quarantined bytes, saturating at zero.
    pub const fn grantable(&self) -> u64 {
        self.total
            .saturating_sub(self.reserved)
            .saturating_sub(self.granted)
            .saturating_sub(self.quarantined)
    }

    /// Charge a new allocation, rounding up to [`DMEM_UNIT_BYTES`].
    pub fn charge(&mut self, bytes: u64) -> Result<(), LedgerError> {
        let rounded = round_up(bytes)?;
        if rounded > self.grantable() {
            return Err(LedgerError::ExceedsCap);
        }
        match self.granted.checked_add(rounded) {
            Some(next) => {
                self.granted = next;
                Ok(())
            }
            None => Err(LedgerError::Overflow),
        }
    }

    /// Return a cleanly freed allocation to the grantable pool.
    pub fn release(&mut self, bytes: u64) -> Result<(), LedgerError> {
        let rounded = round_up(bytes)?;
        if rounded > self.granted {
            return Err(LedgerError::OverRelease);
        }
        self.granted -= rounded;
        Ok(())
    }

    /// Move a crashed process's grant to quarantine instead of freeing it: the
    /// hardware still holds the memory until the device is reset.
    pub fn quarantine(&mut self, bytes: u64) -> Result<(), LedgerError> {
        let rounded = round_up(bytes)?;
        if rounded > self.granted {
            return Err(LedgerError::OverRelease);
        }
        match self.quarantined.checked_add(rounded) {
            Some(next) => {
                self.granted -= rounded;
                self.quarantined = next;
                Ok(())
            }
            None => Err(LedgerError::Overflow),
        }
    }

    /// A reset has been acknowledged: quarantined bytes return to the pool.
    pub fn drain(&mut self) {
        self.quarantined = 0;
    }

    /// True once quarantine exceeds 4 GiB or a quarter of the card (§6): the
    /// device is marked `Failed` instead of leaking silently.
    pub const fn over_quarantine_cap(&self) -> bool {
        self.quarantined > QUARANTINE_LIMIT_BYTES || self.quarantined > self.total / 4
    }
}

/// Round `bytes` up to [`DMEM_UNIT_BYTES`]; zero or overflow is an error.
pub const fn round_up(bytes: u64) -> Result<u64, LedgerError> {
    if bytes == 0 {
        return Err(LedgerError::ZeroSize);
    }
    match bytes.checked_add(DMEM_UNIT_BYTES - 1) {
        Some(rounded) => Ok(rounded / DMEM_UNIT_BYTES * DMEM_UNIT_BYTES),
        None => Err(LedgerError::Overflow),
    }
}
