//! Owned ACPI root admission, independent of firmware services and page tables.
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};

pub const RSDP_V2_BYTES: usize = 36;
pub const MAX_RSDP_BYTES: usize = 4096;
pub const RSDP_V1_BYTES: usize = 20;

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

/// The declared root length, bounded before any extended read.
///
/// ACPI 1.0 (revision 0) publishes only the 20-byte prefix and an RSDT.
/// ACPI 2.0+ declares a 36..4096-byte prefix with an XSDT. Revision 1 is
/// not an ACPI revision: it still needs the 2.0 header and stays refused.
pub fn root_length(prefix: &[u8]) -> Result<usize, &'static str> {
    if prefix.len() < RSDP_V1_BYTES {
        return Err("RSDP: ACPI 1.0 header is truncated");
    }
    if prefix[15] == 0 {
        return Ok(RSDP_V1_BYTES);
    }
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

/// Stage firmware reads by revision, checking coverage before each read.
/// The reader lends bytes only for the requested prefix; nothing is published
/// here. Success proves coverage of the returned declared length, which the
/// caller can then copy into owned storage and validate with `check_rsdp`.
pub fn capture_length<'a>(
    mut covered: impl FnMut(usize) -> bool,
    mut read: impl FnMut(usize) -> &'a [u8],
) -> Result<usize, &'static str> {
    if !covered(RSDP_V1_BYTES) {
        return Err("RSDP: header is outside readable firmware data RAM");
    }
    let prefix = read(RSDP_V1_BYTES);
    if prefix.len() < RSDP_V1_BYTES {
        return Err("RSDP: ACPI 1.0 header is truncated");
    }
    let len = if prefix[15] == 0 {
        root_length(prefix)?
    } else {
        if !covered(RSDP_V2_BYTES) {
            return Err("RSDP: header is outside readable firmware data RAM");
        }
        root_length(read(RSDP_V2_BYTES))?
    };
    if !covered(len) {
        return Err("RSDP: declared body is outside readable firmware data RAM");
    }
    Ok(len)
}

pub fn checksum_ok(bytes: &[u8]) -> bool {
    bytes.iter().fold(0u8, |acc, b| acc.wrapping_add(*b)) == 0
}

/// Validate the checksums the root's revision actually publishes, then return
/// the address of its root table: the 32-bit RSDT for revision 0, the XSDT for
/// 2.0+. Revision 1 is not an ACPI revision and stays refused. No allocation.
pub fn check_rsdp(bytes: &[u8]) -> Result<u64, &'static str> {
    let len = root_length(bytes)?;
    if len > bytes.len() {
        return Err("RSDP: declared length exceeds readable bytes");
    }
    if bytes.get(..8) != Some(&b"RSD PTR "[..]) {
        return Err("RSDP: signature is not RSD PTR");
    }
    if !checksum_ok(&bytes[..RSDP_V1_BYTES]) {
        return Err("RSDP: the always-present checksum does not balance");
    }
    let root = match bytes[15] {
        0 => u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]) as u64,
        1 => return Err("RSDP: revision publishes no XSDT"),
        _ => {
            if !checksum_ok(&bytes[..len]) {
                return Err("RSDP: extended checksum does not balance");
            }
            // SAFETY: root_length proved len >= 36 and len <= bytes.len().
            let rsdp = unsafe { &*(bytes.as_ptr() as *const Rsdp) };
            rsdp.xsdt_address
        }
    };
    if root == 0 || root.checked_add(36).is_none() {
        return Err("RSDP: XSDT header address is null or overflows");
    }
    Ok(root)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Root {
    /// Firmware address for diagnostics only; never dereferenced after capture.
    pub rsdp: u64,
    /// Root table address: XSDT for revision 2+, RSDT for revision 0.
    /// The name stays for the existing post-exit callers and guards.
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

/// Numeric UEFI `MemoryType` discriminants admitted for pre-exit firmware root
/// reads, and the pure classification over them. The kernel passes the public
/// raw field `MemoryType.0`; host tests pass the same integers. This module has
/// no firmware or crate dependency so the host test includes this very file.
pub mod readable_type {
    pub const LOADER_DATA: u32 = 2;
    pub const BOOT_SERVICES_DATA: u32 = 4;
    pub const RUNTIME_SERVICES_DATA: u32 = 6;
    pub const ACPI_RECLAIM: u32 = 9;
    pub const ACPI_NON_VOLATILE: u32 = 10;

    /// The five descriptor types whose ranges may cover an RSDP read.
    /// Everything else — reserved, loader/boot/runtime code, conventional,
    /// unusable, MMIO, MMIO port space, PAL, persistent, unaccepted, and
    /// OEM/OS-loader/custom values — is refused.
    pub fn is_admitted(raw: u32) -> bool {
        matches!(raw,
            LOADER_DATA
            | BOOT_SERVICES_DATA
            | RUNTIME_SERVICES_DATA
            | ACPI_RECLAIM
            | ACPI_NON_VOLATILE)
    }
}

/// Project firmware descriptors `(raw_memory_type, phys_start, page_count)` to
/// the RAM ranges that may cover a pre-exit root read, preserving descriptor
/// order. Pure and dependency-free: the kernel calls this unchanged with
/// `MemoryType.0`, and host tests execute the same classification.
pub fn readable_ranges<I>(descriptors: I) -> impl Iterator<Item = (u64, u64)> + Clone
where
    I: Iterator<Item = (u32, u64, u64)> + Clone,
{
    descriptors
        .filter(|(ty, _, _)| readable_type::is_admitted(*ty))
        .map(|(_, phys, pages)| (phys, pages))
}
