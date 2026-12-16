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
        }
    }
}

/// Validate the consumed MADT subset before decoding topology records.
/// The current topology representation supports a 32-bit LAPIC base only;
/// reject address overrides rather than silently program the wrong controller.
pub fn madt_bytes(table: Option<&[u8]>) -> Result<&[u8], Refusal> {
    let bytes = table.ok_or(Refusal::NoMadt)?;
    if bytes.len() < 44 || bytes.len() > 1024 * 1024 || &bytes[..4] != b"APIC" {
        return Err(Refusal::BadMadt);
    }
    let declared = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    if declared != bytes.len() || bytes.iter().fold(0u8, |s, &b| s.wrapping_add(b)) != 0 {
        return Err(Refusal::BadMadt);
    }
    let lapic = u32::from_le_bytes([bytes[36], bytes[37], bytes[38], bytes[39]]);
    if lapic == 0 || lapic & 0xfff != 0 {
        return Err(Refusal::BadMadt);
    }
    let mut first_io_base = None;
    let mut at = 44usize;
    while at < bytes.len() {
        if bytes.len() - at < 2 {
            return Err(Refusal::BadMadt);
        }
        let kind = bytes[at];
        let len = bytes[at + 1] as usize;
        let minimum = match kind { 0 => 8, 1 => 12, 2 => 10, _ => 2 };
        let end = at.checked_add(len).ok_or(Refusal::BadMadt)?;
        if len < minimum || end > bytes.len() || kind == 5 {
            return Err(Refusal::BadMadt);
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
