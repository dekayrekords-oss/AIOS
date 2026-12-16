//! Owned ACPI root admission, independent of firmware services and page tables.
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};

pub const RSDP_V2_BYTES: usize = 36;
pub const MAX_RSDP_BYTES: usize = 4096;
const RSDP_V1_BYTES: usize = 20;

/// Root System Description Pointer (ACPI 2.0+).
#[repr(C, packed)]
pub struct Rsdp {
    pub signature: [u8; 8], // "RSD PTR "
    pub checksum: u8,
    pub oem_id: [u8; 6],
    pub revision: u8,
    pub rsdt_address: u32, // ACPI 1.0
    pub length: u32,       // ACPI 2.0+: length of RSDP (minimum 36)
    pub xsdt_address: u64, // ACPI 2.0+ 64-bit RSDT address
    pub extended_checksum: u8,
    pub reserved: [u8; 3],
}

/// The declared ACPI 2.0 root length, bounded before any extended read.
pub fn root_length(prefix: &[u8]) -> Result<usize, &'static str> {
    if prefix.len() < RSDP_V2_BYTES {
        return Err("RSDP: ACPI 2.0 header is truncated");
    }
    // SAFETY: the packed prefix is complete; the length is copied by value.
    let rsdp = unsafe { &*(prefix.as_ptr() as *const Rsdp) };
    let len = rsdp.length as usize;
    if !(RSDP_V2_BYTES..=MAX_RSDP_BYTES).contains(&len) {
        return Err("RSDP: declared length is outside 36..4096 bytes");
    }
    Ok(len)
}

pub fn checksum_ok(bytes: &[u8]) -> bool {
    bytes.iter().fold(0u8, |acc, b| acc.wrapping_add(*b)) == 0
}

/// Validate both checksums before accepting the XSDT address. No allocation.
pub fn check_rsdp(bytes: &[u8]) -> Result<u64, &'static str> {
    let len = root_length(bytes)?;
    if len > bytes.len() {
        return Err("RSDP: declared length exceeds readable bytes");
    }
    // SAFETY: the complete packed 36-byte prefix was bounded above.
    let rsdp = unsafe { &*(bytes.as_ptr() as *const Rsdp) };
    if rsdp.signature != *b"RSD PTR " {
        return Err("RSDP: signature is not RSD PTR");
    }
    if !checksum_ok(&bytes[..RSDP_V1_BYTES]) {
        return Err("RSDP: the always-present checksum does not balance");
    }
    if rsdp.revision < 2 {
        return Err("RSDP: revision publishes no XSDT");
    }
    if !checksum_ok(&bytes[..len]) {
        return Err("RSDP: extended checksum does not balance");
    }
    let xsdt = rsdp.xsdt_address;
    if xsdt == 0 || xsdt.checked_add(36).is_none() {
        return Err("RSDP: XSDT header address is null or overflows");
    }
    Ok(xsdt)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Root {
    /// Firmware address for diagnostics only; never dereferenced after capture.
    pub rsdp: u64,
    pub xsdt: u64,
}

/// One-shot publication. Readers see both validated addresses or neither.
pub struct RootSnapshot {
    state: AtomicU8, // 0 = empty, 1 = publishing, 2 = ready, 3 = refused
    rsdp: AtomicU64,
    xsdt: AtomicU64,
    len: AtomicUsize,
    bytes: UnsafeCell<[u8; MAX_RSDP_BYTES]>,
}

// One writer claims state 0 before accessing bytes, then permanently publishes
// state 2 or 3. Only state 2 exposes shared bytes, which are never modified again.
unsafe impl Sync for RootSnapshot {}

impl RootSnapshot {
    pub const fn new() -> Self {
        Self {
            state: AtomicU8::new(0), rsdp: AtomicU64::new(0), xsdt: AtomicU64::new(0),
            len: AtomicUsize::new(0), bytes: UnsafeCell::new([0; MAX_RSDP_BYTES]),
        }
    }

    pub fn capture(&self, rsdp: u64, bytes: &[u8]) -> Result<(), &'static str> {
        if rsdp == 0 || rsdp.checked_add(bytes.len() as u64).is_none() {
            return Err("RSDP: root address is null or overflows");
        }
        let len = root_length(bytes)?;
        if len > bytes.len() {
            return Err("RSDP: declared length exceeds readable bytes");
        }
        self.state.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| "RSDP: root snapshot already captured")?;
        // SAFETY: state 1 belongs to this writer; readers cannot obtain bytes.
        let storage = unsafe { &mut *self.bytes.get() };
        storage[..len].copy_from_slice(&bytes[..len]);
        let owned = &storage[..len];
        let xsdt = match check_rsdp(owned) {
            Ok(xsdt) => xsdt,
            Err(reason) => {
                self.state.store(3, Ordering::Release);
                return Err(reason);
            }
        };
        self.len.store(len, Ordering::Relaxed);
        self.rsdp.store(rsdp, Ordering::Relaxed);
        self.xsdt.store(xsdt, Ordering::Relaxed);
        self.state.store(2, Ordering::Release);
        Ok(())
    }

    pub fn bytes(&self) -> Option<&[u8]> {
        if self.state.load(Ordering::Acquire) != 2 {
            return None;
        }
        let len = self.len.load(Ordering::Relaxed);
        // SAFETY: acquire observed the final publish; state 2 is immutable.
        let storage = unsafe { &*self.bytes.get() };
        Some(&storage[..len])
    }

    pub fn get(&self) -> Option<Root> {
        if self.state.load(Ordering::Acquire) != 2 {
            return None;
        }
        Some(Root {
            rsdp: self.rsdp.load(Ordering::Relaxed),
            xsdt: self.xsdt.load(Ordering::Relaxed),
        })
    }
}

/// Coverage by RAM descriptors (start, page count), allowing adjacent ranges
/// and arbitrary input order, but never a gap or wrapped address arithmetic.
pub fn span_covered(
    addr: u64,
    len: usize,
    ranges: impl Iterator<Item = (u64, u64)> + Clone,
) -> bool {
    let Some(end) = addr.checked_add(len as u64) else { return false; };
    if addr == 0 || len == 0 { return false; }
    let mut cursor = addr;
    while cursor < end {
        let mut next = cursor;
        for (start, pages) in ranges.clone() {
            let Some(limit) = pages.checked_mul(4096).and_then(|n| start.checked_add(n))
            else { continue; };
            if start <= cursor && cursor < limit { next = next.max(limit.min(end)); }
        }
        if next == cursor { return false; }
        cursor = next;
    }
    true
}
