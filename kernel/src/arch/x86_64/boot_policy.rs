//! Boot admission for the interrupt topology and calibrated timer.
//! Pure rules shared with host tests; no allocator or hardware access.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    NoMadt,
    BadMadt,
    PitTimeout,
    PitZero,
    PitBadStatus,
    BadCalibration,
    BspIst1,
    BspIst2,
    BspTss,
    BspCpuSetup,
    BspStacks,
    ApicMapping,
}

impl Refusal {
    pub fn message(self) -> &'static [u8] {
        match self {
            Self::NoMadt | Self::BadMadt =>
                b"[BOOT] ERROR: MADT missing, malformed or unsupported; halting\n",
            Self::PitTimeout => b"[BOOT] ERROR: PIT calibration timed out; halting\n",
            Self::PitZero => b"[BOOT] ERROR: PIT returned zero status; halting\n",
            Self::PitBadStatus => b"[BOOT] ERROR: PIT returned invalid status; halting\n",
            Self::BadCalibration =>
                b"[BOOT] ERROR: timer calibration is unusable; halting\n",
            Self::BspIst1 => b"[BOOT] ERROR: BSP IST1 allocation failed; halting\n",
            Self::BspIst2 => b"[BOOT] ERROR: BSP IST2 allocation failed; halting\n",
            Self::BspTss => b"[BOOT] ERROR: BSP TSS unavailable; halting\n",
            Self::BspCpuSetup => b"[BOOT] ERROR: BSP per-CPU setup failed; halting\n",
            Self::BspStacks => b"[BOOT] ERROR: BSP IST1 or IST2 missing; halting\n",
            Self::ApicMapping => b"[BOOT] ERROR: APIC MMIO identity mapping refused; halting\n",
        }
    }
}

/// Validate a LAPIC base address (header field or type-5 override).
/// The kernel LAPIC plumbing programs a 32-bit physical base, so the address
/// must be non-zero, 4 KiB-aligned, and representable as a u32 physical
/// address (no truncation to a wrong APIC).
pub fn lapic_base_valid(addr: u64) -> bool {
    addr != 0
        && addr & 0xfff == 0
        && addr <= u32::MAX as u64
        && addr.checked_add(0xfff).is_some()
}

/// Decode a MADT type-5 Local APIC Address Override record (exactly 12 bytes).
/// Returns the 64-bit LAPIC physical address.
pub fn lapic_address_override(record: &[u8]) -> Option<u64> {
    if record.len() != 12 || record[0] != 5 || record[1] != 12 {
        return None;
    }
    Some(u64::from_le_bytes([
        record[4], record[5], record[6], record[7],
        record[8], record[9], record[10], record[11],
    ]))
}

/// Return the effective LAPIC base for a validated MADT: the single validated
/// type-5 override when present, otherwise the validated 32-bit header field.
/// A valid type-5 override supersedes the header field, so an invalid header is
/// accepted when a valid override is present; with no valid override the header
/// must be valid. Duplicates that agree are accepted; disagreeing or invalid
/// overrides refuse.
pub fn madt_lapic_base(table: &[u8]) -> Result<u64, Refusal> {
    let bytes = madt_bytes(Some(table))?;
    let header = u32::from_le_bytes([bytes[36], bytes[37], bytes[38], bytes[39]]) as u64;
    let mut chosen: Option<u64> = None;
    let mut at = 44usize;
    while at < bytes.len() {
        let len = bytes[at + 1] as usize;
        let end = at + len;
        if bytes[at] == 5 {
            let addr = lapic_address_override(&bytes[at..end]).ok_or(Refusal::BadMadt)?;
            if !lapic_base_valid(addr) {
                return Err(Refusal::BadMadt);
            }
            match chosen {
                Some(prev) if prev != addr => return Err(Refusal::BadMadt),
                Some(_) => {}
                None => chosen = Some(addr),
            }
        }
        at = end;
    }
    match chosen {
        Some(addr) => Ok(addr),
        None if lapic_base_valid(header) => Ok(header),
        None => Err(Refusal::BadMadt),
    }
}

/// Validate the consumed MADT subset before decoding topology records.
/// The current topology representation supports a 32-bit LAPIC base only;
/// a type-5 Local APIC Address Override is accepted only when it is valid and
/// (if repeated) consistent, and it becomes the effective LAPIC base. A valid
/// type-5 override supersedes the 32-bit header field, so the header may be
/// invalid when such an override is present; with no valid override the header
/// field must itself be valid.
pub fn madt_bytes(table: Option<&[u8]>) -> Result<&[u8], Refusal> {
    let bytes = table.ok_or(Refusal::NoMadt)?;
    if bytes.len() < 44 || bytes.len() > 1024 * 1024 || &bytes[..4] != b"APIC" {
        return Err(Refusal::BadMadt);
    }
    let declared = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    if declared != bytes.len() || bytes.iter().fold(0u8, |s, &b| s.wrapping_add(b)) != 0 {
        return Err(Refusal::BadMadt);
    }
    let lapic = u32::from_le_bytes([bytes[36], bytes[37], bytes[38], bytes[39]]) as u64;
    let mut first_io_base = None;
    let mut lapic_override: Option<u64> = None;
    let mut at = 44usize;
    while at < bytes.len() {
        if bytes.len() - at < 2 {
            return Err(Refusal::BadMadt);
        }
        let kind = bytes[at];
        let len = bytes[at + 1] as usize;
        let minimum = match kind { 0 => 8, 1 => 12, 2 => 10, 5 => 12, _ => 2 };
        let end = at.checked_add(len).ok_or(Refusal::BadMadt)?;
        if len < minimum || end > bytes.len() || (kind == 5 && len != 12) {
            return Err(Refusal::BadMadt);
        }
        if kind == 5 {
            let addr = lapic_address_override(&bytes[at..end]).ok_or(Refusal::BadMadt)?;
            if !lapic_base_valid(addr) {
                return Err(Refusal::BadMadt);
            }
            match lapic_override {
                Some(prev) if prev != addr => return Err(Refusal::BadMadt),
                Some(_) => {}
                None => lapic_override = Some(addr),
            }
        }
        if kind == 1 {
            let io = u32::from_le_bytes([bytes[at + 4], bytes[at + 5], bytes[at + 6], bytes[at + 7]]);
            let gsi_base = u32::from_le_bytes([
                bytes[at + 8], bytes[at + 9], bytes[at + 10], bytes[at + 11],
            ]);
            // The version register has an eight-bit maximum pin index, so
            // there can be at most 256 pins. Reserve that whole window here,
            // before MMIO provides the actual count or boot routes base + 1.
            if io == 0 || io & 0xfff != 0 || gsi_base.checked_add(256).is_none() {
                return Err(Refusal::BadMadt);
            }
            if first_io_base.is_none() {
                // Boot initializes only the first I/O APIC. It must own
                // fixed GSIs 1, 2 and 12; no later controller can repair a
                // first base above 1. Hardware supplies the upper bound,
                // checked separately before any fixed route is programmed.
                if gsi_base > 1 {
                    return Err(Refusal::BadMadt);
                }
                first_io_base = Some(gsi_base);
            }
        }
        if kind == 2 {
            let (bus, source, gsi, flags) =
                interrupt_override(&bytes[at..end]).ok_or(Refusal::BadMadt)?;
            if bus != 0 || source >= 16 || flags & !0x000f != 0
                || flags & 0b11 == 0b10 || (flags >> 2) & 0b11 == 0b10
            {
                return Err(Refusal::BadMadt);
            }
            // The routing consumers retain flags keyed by GSI, not a
            // source-to-GSI translation. IRQ1 and IRQ12 therefore require
            // identity mappings; also refuse another source taking either
            // fixed destination. Supporting such firmware needs a routing
            // change, not just decoding the override.
            let fixed_line = source == 1 || source == 12 || gsi == 1 || gsi == 12;
            if fixed_line && gsi != u32::from(source) {
                return Err(Refusal::BadMadt);
            }
        }
        at = end;
    }
    if first_io_base.is_none() {
        return Err(Refusal::BadMadt);
    }
    if lapic_override.is_none() && !lapic_base_valid(lapic) {
        return Err(Refusal::BadMadt);
    }
    Ok(bytes)
}

/// Complete admission once MMIO supplies the first controller's actual
/// maximum pin index (not a pin count): the valid GSI interval is inclusive.
pub fn ioapic_covers_fixed_gsis(base: u32, max_pin_index: u32) -> bool {
    let Some(last_gsi) = base.checked_add(max_pin_index) else {
        return false;
    };
    max_pin_index <= 255 && [1, 2, 12].iter().all(|&gsi| base <= gsi && gsi <= last_gsi)
}

/// Decode the standard ten-byte Interrupt Source Override, including flags.
pub fn interrupt_override(record: &[u8]) -> Option<(u8, u8, u32, u16)> {
    if record.len() < 10 || record[0] != 2 || record[1] as usize != record.len() {
        return None;
    }
    Some((
        record[2],
        record[3],
        u32::from_le_bytes([record[4], record[5], record[6], record[7]]),
        u16::from_le_bytes([record[8], record[9]]),
    ))
}

/// Poll status from channel 0 after programming binary mode 0, LSB/MSB.
/// A null count may still be loading: OUT alone is not completion. Zero and
/// floating-bus 0xff reads are invalid for this programmed mode.
pub fn wait_for_pit(mut read_status: impl FnMut() -> u8, limit: u32) -> (u32, Result<(), Refusal>) {
    for polls in 1..=limit {
        let status = read_status();
        if status == 0 {
            return (polls, Err(Refusal::PitZero));
        }
        if status & 0x3f != 0x30 {
            return (polls, Err(Refusal::PitBadStatus));
        }
        if status & 0xc0 == 0x80 {
            return (polls, Ok(()));
        }
    }
    (limit, Err(Refusal::PitTimeout))
}

/// Convert one completed calibration window, rejecting stopped/backward
/// counters and frequencies too small for the timer and monotonic clock.
pub fn calibration_frequencies(
    pit: Result<(), Refusal>,
    lapic_start: u32,
    lapic_remaining: u32,
    tsc_start: u64,
    tsc_end: u64,
    pit_hz: u64,
    window_ticks: u16,
) -> Result<(u64, u64), Refusal> {
    pit?;
    let bad = Refusal::BadCalibration;
    let bus_elapsed = lapic_start.checked_sub(lapic_remaining).ok_or(bad)? as u64;
    let tsc_elapsed = tsc_end.checked_sub(tsc_start).ok_or(bad)?;
    let bus_hz = bus_elapsed.checked_mul(pit_hz).ok_or(bad)?
        .checked_div(window_ticks as u64).ok_or(bad)?;
    let tsc_hz = tsc_elapsed.checked_mul(pit_hz).ok_or(bad)?
        .checked_div(window_ticks as u64).ok_or(bad)?;
    if bus_hz < 1_000 || tsc_hz < 1_000_000 {
        return Err(bad);
    }
    Ok((bus_hz, tsc_hz))
}

/// IRQ and exception gates switch stacks independently; neither may be null.
pub fn interrupt_stacks_ready(ist1: u64, ist2: u64) -> bool {
    ist1 != 0 && ist2 != 0
}

/// A sampled TSC interval rather than an absolute counter value. Comparing the
/// wrapping elapsed count keeps a timeout finite across one counter wrap.
pub struct TscDeadline {
    start: u64,
    ticks: u64,
}

impl TscDeadline {
    pub fn from_millis(start: u64, hz: u64, ms: u64) -> Option<Self> {
        if hz == 0 {
            return None;
        }
        Some(Self { start, ticks: hz.saturating_mul(ms) / 1000 })
    }

    pub fn expired(&self, now: u64) -> bool {
        now.wrapping_sub(self.start) >= self.ticks
    }
}

/// Keep the executing BSP in slot zero before admitting firmware AP targets.
/// xAPIC destination 255 is broadcast, never a processor to INIT individually.
/// The fixed array prevents excess firmware entries from aliasing a CpuLocal.
pub fn apic_topology<const N: usize>(
    bsp: u32,
    enabled: impl IntoIterator<Item = u32>,
) -> ([u32; N], usize, usize) {
    let mut ids = [0; N];
    if N == 0 || bsp >= 255 {
        return (ids, 0, 0);
    }
    ids[0] = bsp;
    let mut count = 1;
    let mut rejected = 0;
    let mut saw_bsp = false;
    for id in enabled {
        // One normal BSP record is already represented by slot zero. A
        // missing/disabled BSP record cannot make an AP become the BSP.
        if id == bsp && !saw_bsp {
            saw_bsp = true;
            continue;
        }
        if id >= 255 || ids[..count].contains(&id) || count == N {
            rejected += 1;
            continue;
        }
        ids[count] = id;
        count += 1;
    }
    (ids, count, rejected)
}

/// A fixed low page must be wholly free RAM in the final firmware map.
/// `free` is true only for Conventional memory: loader/firmware allocations,
/// reserved pages and holes are not scratch space. No allocation occurs here.
pub fn low_page_available(
    page: u64,
    descriptors: impl IntoIterator<Item = (u64, u64, bool)>,
) -> bool {
    const PAGE: u64 = 4096;
    if page == 0 || page >= 0x10_0000 || page % PAGE != 0 {
        return false;
    }
    let page_end = page + PAGE;
    let mut covered = false;
    for (start, pages, free) in descriptors {
        let Some(end) = pages.checked_mul(PAGE).and_then(|bytes| start.checked_add(bytes)) else {
            return false;
        };
        if start < page_end && page < end {
            if !free || start > page || end < page_end {
                return false;
            }
            covered = true;
        }
    }
    covered
}

/// Failure steps where an AP halts permanently during `ap_main`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApHaltReason {
    FpuInit,
    LaunchWait,
    ClaimOnline,
    MarkParked,
}

impl ApHaltReason {
    /// Non-zero atomic latch encoding (`1..=4`, reserving `0` for empty and
    /// bit 7 for the print-once claim flag).
    pub const fn code(self) -> u8 {
        match self {
            Self::FpuInit => 1,
            Self::LaunchWait => 2,
            Self::ClaimOnline => 3,
            Self::MarkParked => 4,
        }
    }

    /// Decode a latched reason code (ignoring the printed bit).
    pub const fn from_code(code: u8) -> Option<Self> {
        match code & 0x7f {
            1 => Some(Self::FpuInit),
            2 => Some(Self::LaunchWait),
            3 => Some(Self::ClaimOnline),
            4 => Some(Self::MarkParked),
            _ => None,
        }
    }

    /// Short distinct failure description for each AP halt branch.
    pub fn step(self) -> &'static [u8] {
        match self {
            Self::FpuInit => b"fpu init_ap failed",
            Self::LaunchWait => b"launch wait rejected",
            Self::ClaimOnline => b"claim_online failed",
            Self::MarkParked => b"mark_parked failed",
        }
    }
}

/// Stack buffer large enough for any formatted AP halt reason line (`usize::MAX`
/// has 20 decimal digits on 64-bit targets).
pub const AP_HALT_REASON_CAP: usize = 96;

/// Format one short AP halt reason into a caller-provided stack buffer without
/// allocating, taking locks, or panicking. Returns the written byte slice.
pub fn format_ap_halt_reason(
    buf: &mut [u8; AP_HALT_REASON_CAP],
    cpu: usize,
    reason: ApHaltReason,
) -> &[u8] {
    fn push(buf: &mut [u8; AP_HALT_REASON_CAP], len: &mut usize, bytes: &[u8]) {
        let room = buf.len().saturating_sub(*len);
        let take = bytes.len().min(room);
        buf[*len..*len + take].copy_from_slice(&bytes[..take]);
        *len += take;
    }

    let mut len = 0usize;
    push(buf, &mut len, b"[SMP] AP cpu");
    let mut digits = [0u8; 20];
    let mut n = cpu;
    let mut d = digits.len();
    loop {
        d -= 1;
        digits[d] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 || d == 0 {
            break;
        }
    }
    push(buf, &mut len, &digits[d..]);
    push(buf, &mut len, b": ");
    push(buf, &mut len, reason.step());
    push(buf, &mut len, b"; halting\n");
    &buf[..len]
}

/// Per-CPU atomic latch storing one AP's first halt reason and a one-shot
/// printed flag so either the AP (under a non-waiting console try-lock) or the
/// BSP (at its SMP summary or before the first desktop frame) prints it once.
pub struct ApHaltLatch(core::sync::atomic::AtomicU8);

impl ApHaltLatch {
    const EMPTY: u8 = 0;
    const PRINTED_BIT: u8 = 0x80;

    pub const fn new() -> Self {
        Self(core::sync::atomic::AtomicU8::new(Self::EMPTY))
    }

    /// Record the first halt reason for this AP. Never overwrites a prior
    /// reason and never clears the printed bit.
    pub fn record(&self, reason: ApHaltReason) -> bool {
        self.0
            .compare_exchange(
                Self::EMPTY,
                reason.code(),
                core::sync::atomic::Ordering::AcqRel,
                core::sync::atomic::Ordering::Acquire,
            )
            .is_ok()
    }

    /// True while a halt reason is latched and not yet claimed for printing.
    pub fn has_pending(&self) -> bool {
        let state = self.0.load(core::sync::atomic::Ordering::Acquire);
        state != Self::EMPTY && (state & Self::PRINTED_BIT) == 0
    }

    /// Atomically claim an unprinted latched reason. At most one caller across
    /// AP try-lock and BSP drains can observe `Some(reason)` for this slot.
    pub fn claim_for_print(&self) -> Option<ApHaltReason> {
        let mut current = self.0.load(core::sync::atomic::Ordering::Acquire);
        loop {
            if current == Self::EMPTY || (current & Self::PRINTED_BIT) != 0 {
                return None;
            }
            let reason = ApHaltReason::from_code(current)?;
            match self.0.compare_exchange(
                current,
                current | Self::PRINTED_BIT,
                core::sync::atomic::Ordering::AcqRel,
                core::sync::atomic::Ordering::Acquire,
            ) {
                Ok(_) => return Some(reason),
                Err(observed) => current = observed,
            }
        }
    }

    /// Claim an unprinted latched reason and format it into `buf`, returning
    /// the written byte length (`0` if empty or already claimed).
    pub fn claim_and_format(
        &self,
        buf: &mut [u8; AP_HALT_REASON_CAP],
        cpu: usize,
    ) -> usize {
        let Some(reason) = self.claim_for_print() else {
            return 0;
        };
        format_ap_halt_reason(buf, cpu, reason).len()
    }
}

/// Pending AP halt slot passed to a locked console emitter so the latch's
/// printed bit is set only after the console lock is actually acquired.
pub struct ApHaltClaim<'a> {
    latch: &'a ApHaltLatch,
    cpu: usize,
}

impl ApHaltClaim<'_> {
    /// Atomically claim the latched reason and format it into `buf`, returning
    /// the written byte length (`0` if already claimed).
    pub fn claim_and_format(self, buf: &mut [u8; AP_HALT_REASON_CAP]) -> usize {
        self.latch.claim_and_format(buf, self.cpu)
    }
}

/// Drain every latched, not-yet-printed AP halt reason (`1..latches.len()`).
///
/// `emit_locked` must call `claim.claim_and_format(buf)` only after acquiring
/// the console lock and return `false` without claiming when bounded lock
/// acquisition is refused, leaving the latch pending for a later drain.
pub fn drain_ap_halt_latches(
    latches: &[ApHaltLatch],
    mut emit_locked: impl FnMut(ApHaltClaim<'_>) -> bool,
) {
    for (cpu, latch) in latches.iter().enumerate().skip(1) {
        if !latch.has_pending() {
            continue;
        }
        if !emit_locked(ApHaltClaim { latch, cpu }) {
            break;
        }
    }
}
