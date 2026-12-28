//! The desktop can pass a Qwen status lamp and a receipt nonce and an archive cursor.
//! Never accept coordinates, velocity, elapsed time, targets or motion commands.
use super::{
    robot_packet as wire,
    slide_page::{fresh, History, ARCHIVE_DEPTH, DEPTH, MS, PERIOD, REPORT_WORDS, SENSOR_TTL},
};
pub const BYTES: usize = 176;
pub type Stats = [u64; REPORT_WORDS];

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Credit {
    pub state: u8,
    pub nonce: u32,
    pub through: u32,
}
pub struct Decoder {
    buf: [u8; 12],
    n: usize,
    subscribed: bool,
    extended: bool,
    finish: bool,
}
impl Decoder {
    pub const fn new() -> Self {
        Self {
            buf: [0; 12],
            n: 0,
            subscribed: false,
            extended: false,
            finish: false,
        }
    }
    // Read only with the validated credit returned by the latest push.
    pub fn subscribed(&self) -> bool {
        self.subscribed
    }
    pub fn finish_requested(&self) -> bool {
        self.finish
    }
    pub fn extended(&self) -> bool {
        self.extended
    }
    pub fn push(&mut self, c: u8) -> Option<Credit> {
        self.extended = false;
        self.finish = false;
        self.subscribed = false;
        if self.n == 0 && c != b'S' {
            return None;
        }
        self.buf[self.n] = c;
        self.n += 1;
        // Legacy launchers can still retire the lease. Only stop is
        // accepted from S5, with its original length and checksum. The
        // caller enforces the same strictly increasing nonce as for S8.
        if self.n == 8 && self.buf[1] == b'5' && self.buf[2] == 255 {
            let b = self.buf;
            let nonce = u32::from_le_bytes([b[3], b[4], b[5], 0]);
            if nonce != 0 && wire::crc(&b[..6]) == u16::from_le_bytes([b[6], b[7]]) {
                self.n = 0;
                return Some(Credit {
                    state: 255,
                    nonce,
                    through: 0,
                });
            }
        }
        if self.n < 12 {
            return None;
        }
        let b = self.buf;
        self.n = 0;
        let nonce = u32::from_le_bytes([b[3], b[4], b[5], 0]);
        let through = u32::from_le_bytes([b[6], b[7], b[8], b[9]]);
        if matches!(b[1], b'8' | b'9' | b'A')
            && through <= wire::TICK_MASK
            && (b[2] <= 7 || b[2] == 0xff)
            && nonce != 0
            && wire::crc(&b[..10]) == u16::from_le_bytes([b[10], b[11]])
        {
            self.extended = b[1] == b'A';
            self.subscribed = (self.extended || b[1] == b'9') && b[2] != 255;
            self.finish = (self.extended || b[1] == b'9') && b[2] == 255;
            return Some(Credit {
                state: b[2],
                nonce,
                through,
            });
        }
        if let Some(i) = b[1..].iter().position(|&x| x == b'S') {
            self.buf.copy_within(i + 1.., 0);
            self.n = 11 - i;
        }
        None
    }
}
// A checked S9 stop asks for one archive suffix. No retry protocol, commands,
// or new sensor readings. Fill only after both writers have gone. Do not arm
// the transmitter until the mappings and CPU reservation have been released.
const END_CAP: usize = (18 + 14 * DEPTH).next_multiple_of(16);
// Keep the old buffer type and its tested transmission limits. Only SA
// can request the larger retirement packet, with the same 350 ms lifetime.
const WIDE_CAP: usize = (18 + 14 * ARCHIVE_DEPTH).next_multiple_of(16);
pub type EndFeed = FinalPacket<END_CAP>;
pub type ArchiveEnd = FinalPacket<WIDE_CAP>;
const _: () = assert!(
    core::mem::size_of::<EndFeed>() < core::mem::size_of::<ArchiveEnd>() && WIDE_CAP <= 2048
);
pub struct FinalPacket<const N: usize> {
    bytes: [u8; N],
    len: usize,
    sent: usize,
    until: u64,
}
impl<const N: usize> FinalPacket<N> {
    pub const fn new() -> Self {
        Self {
            bytes: [0; N],
            len: 0,
            sent: 0,
            until: 0,
        }
    }
    pub fn capture(&mut self, stop: Credit, last: u64, history: &History) -> Option<usize> {
        self.capture_profile(stop, last, history, false)
    }
    pub fn capture_profile(
        &mut self,
        stop: Credit,
        last: u64,
        history: &History,
        extended: bool,
    ) -> Option<usize> {
        self.len = 0;
        self.sent = 0;
        self.until = 0;
        let depth = if extended { ARCHIVE_DEPTH } else { DEPTH };
        if stop.state != 255
            || !(1..1 << 24).contains(&stop.nonce)
            || !(1..=wire::TICK_MASK as u64).contains(&last)
            || u64::from(stop.through) > last
        {
            return None;
        }
        let n = (last - u64::from(stop.through)).min(depth as u64) as usize;
        let len = (18 + 14 * n).next_multiple_of(16);
        let b = self.bytes.get_mut(..len)?;
        b.fill(0);
        b[..4].copy_from_slice(if extended { b"F24!" } else { b"F20!" });
        b[4..7].copy_from_slice(&stop.nonce.to_le_bytes()[..3]);
        b[7] = n as u8;
        b[8..12].copy_from_slice(&(last as u32).to_le_bytes());
        b[12..16].copy_from_slice(&stop.through.to_le_bytes());
        let mut prev = 0;
        for (i, row) in b[16..16 + 14 * n].chunks_exact_mut(14).enumerate() {
            let tick = last - n as u64 + 1 + i as u64;
            let [_, stamp, um, speed, check] = if extended {
                history.retained(tick)
            } else {
                history.sample(tick)
            }?;
            let v = speed as i64;
            if stamp <= prev
                || stamp >= (1u64 << 31) * 1_000_000_000
                || !(20_000..=480_000).contains(&um)
                || !(-160..=160).contains(&v)
            {
                return None;
            }
            prev = stamp;
            row[..8].copy_from_slice(&stamp.to_le_bytes());
            let packed = (um as u32) | (((v + 160) as u32) << 19);
            row[8..12].copy_from_slice(&packed.to_le_bytes());
            row[12..].copy_from_slice(&u16::try_from(check).ok()?.to_le_bytes());
        }
        let check = wire::crc(&b[..len - 2]);
        b[len - 2..].copy_from_slice(&check.to_le_bytes());
        self.len = len;
        Some(n)
    }
    pub fn arm(&mut self, now: u64) {
        if now != 0 && self.len != 0 {
            self.until = now.saturating_add(350 * MS);
        }
    }
    // At most four 16-byte FIFO admissions per ordinary service call.
    // Finish any preceding A18 before the one-shot final packet.
    pub fn flush(
        &mut self,
        now: u64,
        prior: &[u8],
        offset: &mut usize,
        mut write: impl FnMut(&[u8]) -> bool,
    ) {
        if self.until == 0 {
            return;
        }
        if now == 0 || now >= self.until {
            self.until = 0;
            return;
        }
        for _ in 0..4 {
            if *offset < prior.len() {
                if !write(&prior[*offset..*offset + 16]) {
                    return;
                }
                *offset += 16;
            } else if self.sent < self.len {
                if !write(&self.bytes[self.sent..self.sent + 16]) {
                    return;
                }
                self.sent += 16;
            } else {
                self.until = 0;
                break;
            }
        }
    }
}

const SERVICE_FIFOS: usize = 4;

/// Share the UART write allowance between old bytes and a newly packed
/// reply in one desktop pass. A busy FIFO ends this turn even if the
/// other producer would also like to send. Never poll for availability.
pub(super) fn fifo_turn(mut write: impl FnMut(&[u8]) -> bool) -> impl FnMut(&[u8]) -> bool {
    let mut left = SERVICE_FIFOS;
    move |bytes| {
        if left == 0 {
            return false;
        }
        if !write(bytes) {
            left = 0;
            return false;
        }
        left -= 1;
        true
    }
}

/// A separate completion event on the BSP, after the compositor has
/// transferred a real frame. Only continue an immutable A24 packet that
/// the ordinary service has already started. No new credit, mark or poll.
pub(super) struct PresentTail {
    pub(super) turns: u32,
    pub(super) blocks: u32,
    pub(super) completions: u32,
    pub(super) busy: u32,
}
impl PresentTail {
    pub(super) const fn new() -> Self {
        Self { turns: 0, blocks: 0, completions: 0, busy: 0 }
    }
    pub(super) fn drain(
        &mut self,
        active: bool,
        data: &[u8],
        offset: &mut usize,
        mut write: impl FnMut(&[u8]) -> bool,
    ) -> bool {
        if !active
            || !(112..=MAX_FRAME).contains(&data.len())
            || data.len() % 16 != 0
            || !data.starts_with(b"A24!")
            || *offset == 0
            || *offset >= data.len()
            || *offset % 16 != 0
        {
            return false;
        }
        self.turns = self.turns.saturating_add(1);
        for _ in 0..SERVICE_FIFOS {
            if !write(&data[*offset..*offset + 16]) {
                self.busy = self.busy.saturating_add(1);
                break;
            }
            *offset += 16;
            self.blocks = self.blocks.saturating_add(1);
            if *offset == data.len() {
                self.completions = self.completions.saturating_add(1);
                return true;
            }
        }
        false
    }
}

// A single optional readback slot on the existing observation link.
// A P19! record is exactly one 16-byte FIFO. It reports a *completed*
// compositor transfer, not scanout, model completion or a motion command.
// Fields are the display sequence and source tick (u24 LE), sample-to-
// present time (u32 ns), and the same CRC16 as the telemetry stream.
pub struct PresentFeed {
    until: u64,
    pending: Option<[u8; 16]>,
    sent: u32,
    dropped: u32,
}
impl PresentFeed {
    pub const fn new() -> Self {
        Self {
            until: 0,
            pending: None,
            sent: 0,
            dropped: 0,
        }
    }
    fn discard(&mut self) {
        if self.pending.take().is_some() {
            self.dropped = self.dropped.saturating_add(1);
        }
    }
    pub fn activate(&mut self, enabled: bool, now: u64) {
        if !enabled || now >= self.until {
            self.discard();
        }
        self.until = if enabled {
            now.saturating_add(250 * MS)
        } else {
            0
        };
    }
    pub fn presented(&mut self, now: u64, stamp: u64, tick: u64, ordinal: u32) {
        self.discard();
        if now >= self.until {
            return;
        }
        let age = now.checked_sub(stamp).and_then(|v| u32::try_from(v).ok());
        if stamp == 0
            || !(1..=wire::TICK_MASK as u64).contains(&tick)
            || ordinal == 0
            || u64::from(ordinal) > tick
            || age.is_none()
        {
            self.dropped = self.dropped.saturating_add(1);
            return;
        }
        let mut record = [0u8; 16];
        record[..4].copy_from_slice(b"P19!");
        record[4..7].copy_from_slice(&ordinal.to_le_bytes()[..3]);
        record[7..10].copy_from_slice(&tick.to_le_bytes()[..3]);
        record[10..14].copy_from_slice(&age.unwrap_or_default().to_le_bytes());
        let check = wire::crc(&record[..14]);
        record[14..].copy_from_slice(&check.to_le_bytes());
        self.pending = Some(record);
    }

    // A mark may precede or follow a telemetry packet, never split it.
    // Stop on the first refusal. A later frame replaces any pending mark.
    // The boolean counts only completed A18/A24 packets, once each.
    pub fn flush(
        &mut self,
        now: u64,
        data: &[u8],
        offset: &mut usize,
        mut write: impl FnMut(&[u8]) -> bool,
    ) -> bool {
        if now >= self.until {
            self.discard();
        }
        if *offset > data.len() || data.len() % 16 != 0 || *offset % 16 != 0 {
            return false;
        }
        let start = *offset;
        for _ in 0..SERVICE_FIFOS {
            if *offset == 0 || *offset == data.len() {
                if let Some(record) = self.pending.as_ref() {
                    if !write(record) {
                        break;
                    }
                    self.pending = None;
                    self.sent = self.sent.saturating_add(1);
                    continue;
                }
            }
            if *offset == data.len() || !write(&data[*offset..*offset + 16]) {
                break;
            }
            *offset += 16;
        }
        start < data.len() && *offset == data.len()
    }
    pub fn counts(&self) -> [u32; 3] {
        [self.sent, self.dropped, u32::from(self.pending.is_some())]
    }
}

fn age(now: u64, t: u64) -> u8 {
    if t == 0 || now < t {
        255
    } else {
        ((now - t) / MS).min(255) as u8
    }
}
/// Only the desktop uses this schedule. The control clock is independent.
/// Return the following display deadline when a *new* validated report may
/// be painted. A None result never withholds a telemetry response.
///
/// A stable loop used to add 16 ms to the time the caller happened to run.
/// Instead, sample every fourth control slot. If the expected publication is
/// still in flight, leave the session free to process input and serial I/O.
/// The grace interval belongs to the original deadline, not the next poll.
/// Late calls take at most one current snapshot and skip intervening slots.
pub(super) fn next_paint(arm: u64, due: u64, stamp: u64, now: u64) -> Option<u64> {
    let target = due.max(arm);
    if arm == 0 || stamp < arm || now < target || !fresh(stamp, now, SENSOR_TTL) {
        return None;
    }
    if stamp < target && now - target < MS {
        return None;
    }
    let slot = now - (now - arm) % PERIOD;
    slot.checked_add(4 * PERIOD)
}

pub fn screen(s: &Stats, state: u8, now: u64) -> Option<wire::Frame> {
    let speed = s[3] as i64;
    if !fresh(s[1], now, SENSOR_TTL)
        || s[0] == 0
        || s[0] > wire::TICK_MASK as u64
        || !(20_000..=480_000).contains(&s[2])
        || !(-160..=160).contains(&speed)
        || !(20..=480).contains(&s[4])
        || s[5] > 3
        || state > 7
        || s[6] >= s[0]
        || s[7] > s[8]
        || s[8] > s[1]
        || s[9] > s[6]
        || (s[5] & 1 != 0 && speed != 0)
        || (s[5] & 1 == 0 && (s[9] == 0 || !super::slide_page::usable_at(s[6], s[7], s[0], s[1])))
    {
        return None;
    }
    Some(wire::Frame {
        tick: s[0] as u32,
        position: ((s[2] + 500) / 1000) as u16,
        speed: speed as i16,
        goal: s[4] as u16,
        age_ms: age(now, s[1]),
        net_age_ms: age(now, s[7]),
        flags: s[5] as u8 | (state << 2),
    })
}
pub fn packet(
    s: &Stats,
    state: u8,
    now: u64,
    nonce: u32,
    paints: u32,
    cpu: [u8; 2],
) -> Option<[u8; BYTES]> {
    let frame = screen(s, state, now)?;
    if nonce == 0 || nonce > 0xffffff || cpu != [2, 4] {
        return None;
    }
    let mut b = [0; BYTES];
    b[..4].copy_from_slice(b"A15!");
    b[4..8].copy_from_slice(&frame.tick.to_le_bytes());
    for (out, x) in b[8..40].chunks_exact_mut(8).zip([s[1], now, s[7], s[8]]) {
        out.copy_from_slice(&x.to_le_bytes());
    }
    for (out, x) in b[40..76].chunks_exact_mut(4).zip([
        s[6],
        s[9],
        s[10],
        s[11],
        s[26],
        s[28],
        paints as u64,
        s[27],
        s[2],
    ]) {
        out.copy_from_slice(&u32::try_from(x).ok()?.to_le_bytes());
    }
    b[76..78].copy_from_slice(&frame.speed.to_le_bytes());
    b[78..80].copy_from_slice(&frame.goal.to_le_bytes());
    b[80] = s[5] as u8;
    b[81] = state;
    b[82..84].copy_from_slice(&cpu);
    b[84..88].copy_from_slice(&u32::try_from(s[12] / 1000).ok()?.to_le_bytes());
    b[88..92].copy_from_slice(&nonce.to_le_bytes());
    b[92..94].copy_from_slice(&((1000 * MS / super::slide_page::PERIOD) as u16).to_le_bytes());
    for (out, x) in b[94..174].chunks_exact_mut(8).zip(&s[16..26]) {
        out.copy_from_slice(&x.to_le_bytes());
    }
    let check = wire::crc(&b[..174]);
    b[174..].copy_from_slice(&check.to_le_bytes());
    Some(b)
}

// A18 is a compact representation of the same validated observation. Its
// latest state is ALWAYS independent of archive progress. Each row carries
// the CRC of the original 80-byte CDR, not of a rounded display coordinate.
// The oldest ten missing rows that are still resident follow. An observer
// can be at most 47 rows behind before a gap becomes explicit.
pub const MAX_ROWS: usize = 10;
pub const MAX_FRAME: usize = 208;
pub struct Burst {
    pub data: [u8; MAX_FRAME],
    pub len: usize,
}

pub fn burst(
    s: &Stats,
    credit: Credit,
    now: u64,
    paints: u32,
    cpu: [u8; 2],
    history: &History,
) -> Option<Burst> {
    pack_history(s, credit, now, paints, cpu, history, false)
}
fn pack_history(
    s: &Stats,
    credit: Credit,
    now: u64,
    paints: u32,
    cpu: [u8; 2],
    history: &History,
    extended: bool,
) -> Option<Burst> {
    let depth = if extended { ARCHIVE_DEPTH } else { DEPTH };
    let full = packet(s, credit.state, now, credit.nonce, paints, cpu)?;
    let tick = s[0];
    let through = credit.through as u64;
    if through > tick {
        return None;
    }
    let mut b = [0; MAX_FRAME];
    b[..4].copy_from_slice(if extended { b"A24!" } else { b"A18!" });
    b[4..94].copy_from_slice(&full[4..94]);
    b[94..96].copy_from_slice(&wire::crc(&full[94..174]).to_le_bytes());
    let first = (through + 1)
        .max(tick.saturating_sub((depth - 1) as u64))
        .min(tick);
    let back = (tick - first) as usize;
    let count = back.min(MAX_ROWS);
    b[96] = count as u8;
    b[97] = back as u8;
    let mut prev = 0;
    for (i, slot) in b[98..98 + 10 * count].chunks_exact_mut(10).enumerate() {
        let k = first + i as u64;
        let [_, stamp, um, v, check] = if extended {
            history.retained(k)
        } else {
            history.sample(k)
        }?;
        let v = v as i64;
        if stamp <= prev
            || stamp >= s[1]
            || !(20_000..=480_000).contains(&um)
            || !(-160..=160).contains(&v)
        {
            return None;
        }
        prev = stamp;
        let dt = u32::try_from(s[1] - stamp).ok()?;
        let packed = (um as u32) | (((v + 160) as u32) << 19);
        slot[0..4].copy_from_slice(&dt.to_le_bytes());
        slot[4..8].copy_from_slice(&packed.to_le_bytes());
        slot[8..10].copy_from_slice(&u16::try_from(check).ok()?.to_le_bytes());
    }
    let len = (100 + 10 * count).next_multiple_of(16);
    let check = wire::crc(&b[..len - 2]);
    b[len - 2..len].copy_from_slice(&check.to_le_bytes());
    Some(Burst { data: b, len })
}

// The writer may already be filling row N+1 while the report still
// names N. If that evicts the oldest requested row, retain the credit.
// The next ordinary service pass can then use the newer report. There is
// no spin, retry loop or wait for the writer in this path.
pub fn take_burst(
    pending: &mut Option<Credit>,
    s: &Stats,
    lamp: u8,
    now: u64,
    paints: u32,
    cpu: [u8; 2],
    history: &History,
) -> Option<Burst> {
    let c = (*pending)?;
    let b = burst(s, Credit { state: lamp, ..c }, now, paints, cpu, history)?;
    *pending = None;
    Some(b)
}

// Same maximum 208 bytes per normal report and same newest observation.
// The extended request changes only the selectable historical suffix.
pub fn take_archive(
    pending: &mut Option<Credit>,
    s: &Stats,
    lamp: u8,
    now: u64,
    paints: u32,
    cpu: [u8; 2],
    history: &History,
) -> Option<Burst> {
    let c = (*pending)?;
    let packet = pack_history(
        s,
        Credit { state: lamp, ..c },
        now,
        paints,
        cpu,
        history,
        true,
    )?;
    *pending = None;
    Some(packet)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_targets_publication_without_blocking_the_data_link() {
        let arm = 888_333_161;
        let due = arm + 16 * MS;
        for early in [1, 250_000, 999_999] {
            assert_eq!(next_paint(arm, due, due - early, due - early), None);
            assert_eq!(next_paint(arm, due, due - 4 * MS, due + early), None);
            assert_eq!(next_paint(arm, due, due, due + early), Some(due + 16 * MS));
        }
        // Fallback still requires freshness. Repeated service calls do not
        // postpone the one-millisecond cutoff if the writer is delayed.
        assert_eq!(
            next_paint(arm, due, due - 4 * MS, due + MS),
            Some(due + 16 * MS)
        );
        assert_eq!(
            next_paint(arm, due, arm, arm + 40 * MS),
            Some(arm + 56 * MS)
        );
        assert_eq!(next_paint(arm, due, arm, arm + 40 * MS + 1), None);
    }

    #[test]
    fn jitter_never_accumulates_a_phase_error() {
        let arm = 2_684_611_371;
        let mut due = 0;
        let mut drift = 0;
        for i in 0..20_000_u64 {
            let edge = arm + i * 16_000_000;
            let late = (i * 367_001) % 3_999_999;
            let stamp = edge + late / 3;
            let now = edge + late;
            let next = next_paint(arm, due, stamp, now).unwrap();
            assert_eq!(next, edge + 16_000_000);
            assert_eq!(next_paint(arm, next, stamp, now), None);
            // A later report inside the same slot cannot spend it twice.
            assert_eq!(next_paint(arm, next, now + 1, now + 1), None);
            drift += late;
            due = next;
        }
        assert!(drift > 30_000_000_000);
    }

    #[test]
    fn a_long_stall_collapses_to_one_opportunity() {
        let arm = 7;
        let due = arm + 16 * MS;
        for lost in [1, 2, 3, 4, 30, 251, 1_000_000, 1_u64 << 33] {
            for late in [0, 1, 999_999, 1_000_000, 3_999_999] {
                let edge = due + lost * 4_000_000;
                let now = edge + late;
                let next = next_paint(arm, due, edge, now).unwrap();
                assert_eq!(next, edge + 16_000_000);
                assert!(next - now > 12_000_000 && next - now <= 16_000_000);
                assert_eq!(next_paint(arm, next, now + 1, next - 1), None);
                assert_eq!(next_paint(arm, next, next, next), Some(next + 16 * MS));
            }
        }
    }

    #[test]
    fn no_future_or_prearm_snapshot_no_deadline_wrap() {
        let high = u64::MAX;
        assert_eq!(next_paint(0, 0, 1, 1), None);
        assert_eq!(next_paint(99, 0, 98, 103), None);
        assert_eq!(next_paint(99, 0, 100, 99), None);
        assert_eq!(next_paint(99, 0, 99, 99), Some(99 + 16 * MS));
        assert_eq!(next_paint(99, high, high, high - 1), None);
        for headroom in [0, 1, 10_000_000, 15_999_999, 16_000_000, 19_999_999] {
            let a = high - headroom;
            let expected = if headroom >= 16_000_000 {
                Some(a + 16_000_000)
            } else {
                None
            };
            assert_eq!(next_paint(a, 0, a, a), expected);
        }
    }

    #[test]
    fn display_selection_matches_absolute_release_oracle() {
        let mut x = 0x32df_ace5u64;
        let mut draw = 0;
        for _ in 0..60_000 {
            let mut random = || {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                x >> 12
            };
            let a = random() + 100_000_000;
            let due = a + 4_000_000 * (random() % 80);
            let now = due + random() % 80_000_000 - 4_000_000;
            let s = now + 2_000_000 - random() % 54_000_000;
            let mut want = None;
            if now >= due
                && s >= a
                && s <= now
                && s + 40_000_000 >= now
                && (s >= due || now >= due + 1_000_000)
            {
                let mut deadline = a + 16_000_000;
                while deadline <= now + 12_000_000 {
                    deadline += 4_000_000;
                }
                want = Some(deadline);
                draw += 1;
            }
            assert_eq!(next_paint(a, due, s, now), want);
        }
        assert!((30_000..50_000).contains(&draw));
    }

    #[test]
    fn only_a_valid_s9_stop_can_request_the_last_samples() {
        let mut d = Decoder::new();
        for kind in [b'8', b'9'] {
            for state in [0, 7, 255] {
                let mut b = credit(state);
                b[1] = kind;
                let crc = wire::crc(&b[..10]);
                b[10..].copy_from_slice(&crc.to_le_bytes());
                for &x in &b[..11] {
                    assert!(d.push(x).is_none());
                    assert!(!d.finish_requested());
                }
                let c = d.push(b[11]).unwrap();
                assert_eq!(c.state, state);
                assert_eq!(d.finish_requested(), kind == b'9' && state == 255);
                assert_eq!(d.subscribed(), kind == b'9' && state != 255);
                for i in 0..96 {
                    let mut bad = b;
                    bad[i / 8] ^= 1 << (i % 8);
                    let mut temp = Decoder::new();
                    for b in bad {
                        assert!(temp.push(b).is_none());
                        assert!(!temp.finish_requested());
                    }
                }
            }
        }
        let mut legacy = [b'S', b'5', 255, 12, 0, 0, 0, 0];
        let crc = wire::crc(&legacy[..6]);
        legacy[6..].copy_from_slice(&crc.to_le_bytes());
        assert!(legacy.into_iter().find_map(|x| d.push(x)).is_some());
        assert!(!d.finish_requested());
    }
    #[test]
    fn stopped_history_orders_every_available_row_and_binds_its_cdr() {
        #[repr(C, align(4096))]
        struct Block([u8; 4096]);
        let mut block = Block([0; 4096]);
        let history = unsafe { History::mapped(block.0.as_mut_ptr() as usize, 4096) }.unwrap();
        let stop = Credit {
            state: 255,
            nonce: 88771,
            through: 0,
        };
        let mut f = EndFeed::new();
        assert_eq!(f.capture(stop, 110, history), None);
        for t in 1..=110u64 {
            let stamp = 1_999_902_765 + t * 4 * MS + t % 3;
            let um = 20_000 + t * 3000;
            let v = if t % 2 == 0 { -160 } else { 160 };
            let cdr = crate::slide_cdr::encode(stamp, um, v).unwrap();
            history.record(t, stamp, um, v, &cdr);
        }
        for through in 0..=110u32 {
            let n = (110 - through).min(48) as usize;
            assert_eq!(f.capture(Credit { through, ..stop }, 110, history), Some(n));
            let b = &f.bytes[..f.len];
            assert_eq!(f.len, (18 + 14 * n).next_multiple_of(16));
            assert_eq!(&b[..4], b"F20!");
            assert_eq!(&b[4..7], &stop.nonce.to_le_bytes()[..3]);
            assert_eq!(b[7] as usize, n);
            assert_eq!(&b[8..12], &110u32.to_le_bytes());
            assert_eq!(&b[12..16], &through.to_le_bytes());
            for (i, row) in b[16..16 + 14 * n].chunks_exact(14).enumerate() {
                let t = (111 - n + i) as u64;
                let stamp = 1_999_902_765 + t * 4 * MS + t % 3;
                let v = if t % 2 == 0 { -160i64 } else { 160 };
                let um = 20_000 + t * 3000;
                let cdr = crate::slide_cdr::encode(stamp, um, v).unwrap();
                let val = u32::from_le_bytes(row[8..12].try_into().unwrap());
                assert_eq!(val & 0x7ffff, um as u32);
                assert_eq!((val >> 19) as i64 - 160, v);
                assert_eq!(&row[..8], &stamp.to_le_bytes());
                assert_eq!(&row[12..], &wire::crc(&cdr).to_le_bytes());
            }
            assert!(b[16 + n * 14..b.len() - 2].iter().all(|&x| x == 0));
            assert_eq!(
                &b[b.len() - 2..],
                &wire::crc(&b[..b.len() - 2]).to_le_bytes()
            );
            if matches!(through, 0 | 62 | 101 | 109 | 110) {
                println!("AIOS20 through={} bytes={:02x?}", through, b);
            }
        }
        for c in [
            Credit {
                through: 111,
                ..stop
            },
            Credit { state: 7, ..stop },
            Credit { nonce: 0, ..stop },
            Credit {
                nonce: 1 << 24,
                ..stop
            },
        ] {
            assert_eq!(f.capture(c, 110, history), None);
            assert_eq!(f.len, 0);
        }
        for (t, pos, v) in [
            (0, 20_000, 0),
            (1, 20_000, 0),
            (3_000_000_000, 19_999, 0),
            (3_000_000_000, 480_001, 0),
            (3_000_000_000, 30_000, -161),
            (3_000_000_000, 30_000, 161),
        ] {
            history.record(110, t, pos, v, &[0; 80]);
            assert_eq!(f.capture(stop, 110, history), None);
            f.arm(MS);
            f.flush(2 * MS, &[], &mut 0, |_| panic!("invalid archive"));
        }
    }
    #[test]
    fn one_shot_suffix_never_waits_or_preempts_an_earlier_record() {
        let mut f = EndFeed::new();
        f.bytes.fill(177);
        f.len = END_CAP;
        let before = [93u8; MAX_FRAME];
        let mut pos = 16;
        f.flush(10 * MS, &before, &mut pos, |_| panic!("unarmed"));
        f.arm(10 * MS);
        f.flush(11 * MS, &before, &mut pos, |_| false);
        assert_eq!((pos, f.sent), (16, 0));
        let mut collected = Vec::new();
        for i in 0..36 {
            let mut calls = 0;
            f.flush((12 + i) * MS, &before, &mut pos, |b| {
                calls += 1;
                assert_eq!(16, b.len());
                if calls == 3 {
                    return false;
                }
                collected.extend_from_slice(b);
                true
            });
            assert!(calls <= 4);
        }
        assert_eq!(collected, [&before[16..], &f.bytes[..]].concat());
        assert_eq!(pos, MAX_FRAME);
        assert_eq!(f.sent, f.len);
        f.flush(100 * MS, &before, &mut pos, |_| panic!("duplicate"));
        let mut f = EndFeed::new();
        f.len = END_CAP;
        f.arm(MS);
        f.flush(2 * MS, &[], &mut 0, |_| true);
        assert_eq!(f.sent, 64);
        f.flush(350 * MS, &[], &mut 0, |_| false);
        assert_eq!(f.sent, 64);
        f.flush(351 * MS, &[], &mut 0, |_| panic!("expired"));
        f.flush(352 * MS, &[], &mut 0, |_| panic!("already expired"));
    }

    fn credit(state: u8) -> [u8; 12] {
        let mut buf = [b'S', b'8', state, 4, 5, 6, 9, 0, 0, 0, 0, 0];
        let crc = wire::crc(&buf[..10]);
        buf[10..].copy_from_slice(&crc.to_le_bytes());
        buf
    }
    #[test]
    fn frame_feed_requires_a_complete_checked_subscription() {
        let mut d = Decoder::new();
        for state in [0, 2, 7, 255] {
            let mut raw = credit(state);
            raw[1] = b'9';
            let crc = wire::crc(&raw[..10]);
            raw[10..].copy_from_slice(&crc.to_le_bytes());
            for bit in 0..96 {
                let mut bad = raw;
                bad[bit / 8] ^= 1 << (bit % 8);
                let mut check = Decoder::new();
                assert!(bad.into_iter().find_map(|x| check.push(x)).is_none());
            }
            for &x in &raw[..11] {
                assert!(d.push(x).is_none());
            }
            let c = d.push(raw[11]).unwrap();
            assert_eq!(
                c,
                Credit {
                    state,
                    nonce: 0x060504,
                    through: 9
                }
            );
            assert_eq!(d.subscribed(), state != 255);
            assert!(credit(1).into_iter().find_map(|x| d.push(x)).is_some());
            assert!(!d.subscribed());
        }
    }

    #[test]
    fn marks_preserve_latest_pose_and_expire_without_a_receiver() {
        let mut f = PresentFeed::new();
        let mut offset = 0;
        f.presented(17, 1, 1, 1);
        assert!(!f.flush(18, &[], &mut offset, |_| panic!()));
        f.activate(true, 20);
        f.presented(30, 11, 17, 5);
        let mut attempts = 0;
        assert!(!f.flush(31, &[], &mut offset, |_| {
            attempts += 1;
            false
        }));
        assert_eq!(attempts, 1);
        f.presented(35, 12, 19, 6);
        let mut data = Vec::new();
        assert!(!f.flush(36, &[], &mut offset, |b| {
            data.extend_from_slice(b);
            true
        }));
        assert_eq!(&data[..14], b"P19!\x06\x00\x00\x13\x00\x00\x17\x00\x00\x00");
        assert_eq!(wire::crc(&data[..14]).to_le_bytes(), data[14..]);
        assert_eq!(f.counts(), [1, 1, 0]);
        f.presented(50, 45, 24, 7);
        assert!(!f.flush(20 + 250 * MS, &[], &mut offset, |_| panic!()));
        f.activate(true, 300 * MS);
        f.presented(301 * MS, 300 * MS, 29, 8);
        f.activate(false, 302 * MS);
        assert!(!f.flush(303 * MS, &[], &mut offset, |_| panic!()));
        assert_eq!(f.counts(), [1, 3, 0]);
    }

    #[test]
    fn no_wrap_or_clock_substitution_for_invalid_present() {
        let mut f = PresentFeed::new();
        let now = u64::from(u32::MAX) + 10;
        f.activate(true, now);
        for (when, k, n) in [
            (0, 2, 1),
            (now + 1, 2, 1),
            (1, 2, 1),
            (9, 2, 1),
            (10, 2, 0),
            (now, 0, 0),
            (now, 7, 8),
            (now, 1 << 21, 1),
        ] {
            f.presented(now, when, k, n);
        }
        assert_eq!(f.counts(), [0, 8, 0]);
        f.presented(now, 10, 0x1fffff, 0x123456);
        assert!(!f.flush(now, &[], &mut 0, |v| {
            assert_eq!(
                &v[4..14],
                &[0x56, 0x34, 0x12, 0xff, 0xff, 0x1f, 255, 255, 255, 255]
            );
            true
        }));
        assert_eq!(f.counts(), [1, 8, 0]);
    }

    #[test]
    fn one_uart_allowance_covers_old_bytes_marks_and_the_new_reply() {
        let old: [u8; MAX_FRAME] = core::array::from_fn(|i| i as u8);
        let new: [u8; MAX_FRAME] = core::array::from_fn(|i| !(i as u8));
        let mut cases = 0;
        for size in core::iter::once(0).chain((112..=MAX_FRAME).step_by(16)) {
            for split in (0..=size).step_by(16) {
                for next in (112..=MAX_FRAME).step_by(16) {
                    for mark in [false, true] {
                        for ready in 0..=4 {
                            let mut feed = PresentFeed::new();
                            feed.activate(true, 1);
                            if mark {
                                feed.presented(10, 1, 11, 3);
                            }
                            let mut out = old[..split].to_vec();
                            let mut pos = split;
                            let mut second = false;
                            let mut completed = 0;
                            let extent = size + next + usize::from(mark) * 16;
                            for pass in 0..10 {
                                let left = (extent - out.len()) / 16;
                                let permitted = if pass == 0 { ready } else { 4 };
                                let mut calls = 0;
                                let mut offer = fifo_turn(|part| {
                                    calls += 1;
                                    assert_eq!(part.len(), 16);
                                    if calls > permitted {
                                        return false;
                                    }
                                    out.extend_from_slice(part);
                                    true
                                });
                                let data = if second { &new[..next] } else { &old[..size] };
                                completed += usize::from(feed.flush(11 + pass, data, &mut pos, &mut offer));
                                if !second && pos == size {
                                    second = true;
                                    pos = 0;
                                    completed += usize::from(feed.flush(
                                        11 + pass,
                                        &new[..next],
                                        &mut pos,
                                        &mut offer,
                                    ));
                                }
                                drop(offer);
                                // The first busy result ends the entire pass.
                                // An idle turn never calls the device.
                                assert_eq!(calls, left.min(4).min(permitted + 1));
                                assert_eq!(extent - out.len(), left.saturating_sub(permitted) * 16);
                            }
                            assert!(second);
                            assert_eq!(pos, next);
                            assert_eq!(completed, 1 + usize::from(split < size));
                            assert_eq!(feed.counts(), [u32::from(mark), 0, 0]);
                            if mark {
                                let at = if split == 0 { 0 } else { size };
                                let m = &out[at..at + 16];
                                assert_eq!(&m[..14], b"P19!\x03\0\0\x0b\0\0\x09\0\0\0");
                                assert_eq!(&m[14..], &wire::crc(&m[..14]).to_le_bytes());
                                out.drain(at..at + 16);
                            }
                            assert_eq!(&out[..size], &old[..size]);
                            assert_eq!(&out[size..], &new[..next]);
                            cases += 1;
                        }
                    }
                }
            }
        }
        assert_eq!(cases, 5_460);
        println!("WIRE_TURN combinations={cases}");
    }

    #[test]
    fn first_bytes_do_not_wait_for_the_next_desktop_cycle() {
        // A credit arrives just after a poll. A deliberately slow 25 ms
        // desktop can still finish the 13 FIFOs and a mark in four passes.
        fn elapsed(start_now: bool) -> u64 {
            let mut feed = PresentFeed::new();
            feed.activate(true, 1);
            feed.presented(10, 1, 11, 3);
            let mut offset = 0;
            let data = [0x55; MAX_FRAME];
            for pass in 1..=6 {
                let now = pass * 25 * MS;
                let mut offer = fifo_turn(|_| true);
                if pass == 1 {
                    assert!(!feed.flush(now, &[], &mut offset, &mut offer));
                    if !start_now {
                        continue;
                    }
                }
                if feed.flush(now, &data, &mut offset, &mut offer) {
                    assert_eq!(offset, MAX_FRAME);
                    return now;
                }
            }
            panic!("transmission did not finish");
        }
        let old = elapsed(false);
        let new = elapsed(true);
        assert_eq!((old, new), (125 * MS, 100 * MS));
        assert!(old >= 120 * MS && new < 120 * MS);
        println!("WIRE_COST modeled_before_ms=125 modeled_after_ms=100");
    }

    #[test]
    fn split_telemetry_orders_marks_at_packet_edges_with_four_fifos_only() {
        let data: [u8; MAX_FRAME] = core::array::from_fn(|i| i as u8);
        for size in (112..=MAX_FRAME).step_by(16) {
            for split in (0..=size).step_by(16) {
                for busy in 0..=4 {
                    let mut f = PresentFeed::new();
                    f.activate(true, 1);
                    f.presented(10, 1, 11, 3);
                    let mut offset = split;
                    let mut out = data[..split].to_vec();
                    let mut done = 0;
                    for pass in 0..6 {
                        let mut calls = 0;
                        done +=
                            usize::from(f.flush(11 + pass, &data[..size], &mut offset, |chunk| {
                                calls += 1;
                                if pass == 0 && calls > busy {
                                    return false;
                                }
                                out.extend_from_slice(chunk);
                                true
                            }));
                        assert!(calls <= 4);
                        if pass == 0 && busy < 4 && split < size {
                            assert_eq!(calls, (busy + 1).min((size - split) / 16 + 1));
                        }
                    }
                    assert_eq!(done, usize::from(split < size));
                    assert_eq!(f.counts(), [1, 0, 0]);
                    let start = if split == 0 { 0 } else { size };
                    assert_eq!(&out[start..start + 4], b"P19!");
                    out.drain(start..start + 16);
                    assert_eq!(out, &data[..size]);
                }
            }
        }
        // An actual transfer can interleave with ordinary turns. A second
        // presentation supersedes the unsent mark, never the running packet.
        let mut data = data;
        data[..4].copy_from_slice(b"A24!");
        let mut f = PresentFeed::new();
        let mut tail = PresentTail::new();
        let mut offset = 0;
        let mut out = Vec::new();
        f.activate(true, 1);
        {
            let mut send = |chunk: &[u8]| { out.extend_from_slice(chunk); true };
            assert!(!f.flush(10, &data, &mut offset, &mut send));
            assert_eq!(offset, 64);
            f.presented(15, 9, 11, 3);
            assert!(!tail.drain(true, &data, &mut offset, &mut send));
            assert_eq!(offset, 128);
            assert!(!f.flush(20, &data, &mut offset, &mut send));
            assert_eq!(offset, 192);
            f.presented(25, 20, 12, 4);
            assert!(tail.drain(true, &data, &mut offset, &mut send));
            assert_eq!(offset, MAX_FRAME);
            assert!(!tail.drain(true, &data, &mut offset, &mut send));
            assert!(!f.flush(30, &data, &mut offset, &mut send));
        }
        assert_eq!((tail.turns, tail.blocks, tail.completions, tail.busy), (2, 5, 1, 0));
        assert_eq!(f.counts(), [1, 1, 0]);
        assert_eq!(out.len(), MAX_FRAME + 16);
        assert_eq!(&out[..MAX_FRAME], &data);
        assert_eq!(&out[MAX_FRAME..MAX_FRAME + 10], b"P19!\x04\0\0\x0c\0\0");
    }
    #[test]
    fn old_stop_still_works_but_no_old_lamp_or_corrupt_stop() {
        for lamp in 0..=255u8 {
            let mut raw = [b'S', b'5', lamp, 1, 0, 0, 0, 0];
            let check = wire::crc(&raw[..6]);
            raw[6..].copy_from_slice(&check.to_le_bytes());
            let mut d = Decoder::new();
            assert_eq!(
                raw.into_iter().find_map(|x| d.push(x)).is_some(),
                lamp == 255
            );
            assert_eq!(
                credit(2).into_iter().find_map(|x| d.push(x)).unwrap().state,
                2
            );
            if lamp == 255 {
                for bit in 0..64 {
                    let mut altered = raw;
                    altered[bit / 8] ^= 1 << (bit % 8);
                    let mut d = Decoder::new();
                    assert!(altered.into_iter().find_map(|x| d.push(x)).is_none());
                    assert_eq!(
                        credit(255)
                            .into_iter()
                            .find_map(|x| d.push(x))
                            .unwrap()
                            .state,
                        255
                    );
                }
            }
        }
    }

    #[test]
    fn evicted_oldest_slot_keeps_credit_until_a_fresh_snapshot() {
        #[repr(C, align(4096))]
        struct Block([u8; 4096]);
        let mut block = Block([0; 4096]);
        let history = unsafe { History::mapped(block.0.as_mut_ptr() as usize, 4096) }.unwrap();
        let report = |i: u64| {
            let at = i * 4 * MS;
            let mut s = [0; REPORT_WORDS];
            s[..10].copy_from_slice(&[i, at, 230000, 0, 70, 1, 0, 0, 0, 0]);
            let w = crate::slide_cdr::encode(at, 230000, 0).unwrap();
            for (out, chunk) in s[16..26].iter_mut().zip(w.chunks_exact(8)) {
                *out = u64::from_le_bytes(chunk.try_into().unwrap());
            }
            s
        };
        // Slot 1 has been reused for tick 49. The report still says 48.
        for i in 1..=49 {
            let at = i * 4 * MS;
            history.record(
                i,
                at,
                230000,
                0,
                &crate::slide_cdr::encode(at, 230000, 0).unwrap(),
            );
        }
        let grant = Credit {
            state: 1,
            through: 0,
            nonce: 123,
        };
        let mut pending = Some(grant);
        assert!(take_burst(&mut pending, &report(48), 1, 197 * MS, 12, [2, 4], history).is_none());
        assert_eq!(pending, Some(grant));
        let packet =
            take_burst(&mut pending, &report(49), 1, 197 * MS, 12, [2, 4], history).unwrap();
        assert_eq!(packet.data[97], 47); // first retained tick is now 2.
        assert_eq!(&packet.data[88..92], &123u32.to_le_bytes());
        assert_eq!(pending, None);
        assert!(take_burst(&mut pending, &report(49), 1, 197 * MS, 12, [2, 4], history).is_none());
    }

    #[test]
    fn no_unknown_credits_and_recover() {
        for state in 0..=255 {
            let mut d = Decoder::new();
            assert_eq!(
                credit(state).into_iter().find_map(|b| d.push(b)).is_some(),
                state <= 7 || state == 255
            );
        }
        for j in 0..12 {
            let mut d = Decoder::new();
            let mut bad = credit(1);
            bad[j] ^= 8;
            assert_eq!(bad.into_iter().find_map(|b| d.push(b)), None);
            assert_eq!(
                [0, b'S', b'S', 0]
                    .into_iter()
                    .chain(credit(4))
                    .find_map(|b| d.push(b)),
                Some(Credit {
                    state: 4,
                    nonce: 0x060504,
                    through: 9
                })
            );
        }
    }
    #[test]
    fn a_recent_report_cannot_disguise_expired_motion() {
        let mut s = [0; REPORT_WORDS];
        s[..10].copy_from_slice(&[
            101,
            100 * MS,
            234_000,
            160,
            440,
            0,
            99,
            92 * MS,
            92 * MS + 500,
            77,
        ]);
        assert!(screen(&s, 1, 104 * MS).is_some());
        s[7] -= 1;
        assert!(screen(&s, 1, 104 * MS).is_none());
        s[7] = 99 * MS;
        s[8] = 99 * MS + 500;
        s[6] = 98;
        assert!(screen(&s, 1, 104 * MS).is_none());
        s[6] = 99;
        assert!(screen(&s, 1, 104 * MS).is_some());
        s[7] = MS;
        s[8] = 2 * MS;
        s[3] = 0;
        s[4] = 234;
        s[5] = 1;
        let held = screen(&s, 1, 104 * MS).unwrap();
        assert_eq!((held.speed, held.goal), (0, 234));
        assert_ne!(held.flags & 1, 0);
        s[3] = 1;
        assert!(screen(&s, 1, 104 * MS).is_none());
    }

    #[test]
    fn displayed_frame_has_exact_ros_bytes_and_no_fabricated_motion() {
        let mut data = [0; REPORT_WORDS];
        data[..10].copy_from_slice(&[
            9,
            100 * MS,
            230_125,
            (-11i64) as u64,
            54,
            0,
            8,
            96 * MS,
            97 * MS,
            8,
        ]);
        let c = crate::slide_cdr::encode(data[1], data[2], -11).unwrap();
        for (d, x) in data[16..26].iter_mut().zip(c.chunks_exact(8)) {
            *d = u64::from_le_bytes(x.try_into().unwrap());
        }
        let pkt = packet(&data, 1, 103 * MS, 444, 11, [2, 4]).unwrap();
        assert_eq!(pkt[94..174], c);
        assert!(packet(&data, 1, 103 * MS, 444, 11, [2, 6]).is_none());
        assert!(screen(&data, 1, 99 * MS).is_none());
        assert!(screen(&data, 1, 140 * MS + 1).is_none());
        assert_eq!(screen(&data, 1, 103 * MS).unwrap().net_age_ms, 7);
        for (k, x) in [
            (0, 8),
            (2, 10),
            (3, 161),
            (4, 481),
            (5, 1),
            (6, 9),
            (7, 0),
            (8, 101 * MS),
            (9, 9),
        ] {
            let mut d = data;
            d[k] = x;
            assert!(screen(&d, 1, 103 * MS).is_none(), "{k}");
        }
    }

    #[test]
    fn observer_cannot_prompt_motor_or_supply_extra_credit_bits() {
        for (index, value) in [(1, b'5'), (3, 0), (8, 32), (9, 1)] {
            let mut b = credit(1);
            b[index] = value;
            if index == 3 {
                b[4..6].fill(0);
            }
            let check = wire::crc(&b[..10]);
            b[10..].copy_from_slice(&check.to_le_bytes());
            let mut d = Decoder::new();
            assert!(b.into_iter().find_map(|x| d.push(x)).is_none());
            assert!(credit(4).into_iter().find_map(|x| d.push(x)).is_some());
        }
    }

    #[test]
    fn latest_is_immediate_and_history_is_bounded_ordered_and_verifiable() {
        #[repr(C, align(4096))]
        struct Block([u8; 4096]);
        let mut block = Block([0; 4096]);
        let history = unsafe { History::mapped(block.0.as_mut_ptr() as usize, 4096) }.unwrap();
        let mut s = [0; REPORT_WORDS];
        let initial = 1_999_902_765u64;
        let credit = Credit {
            state: 3,
            nonce: 88771,
            through: 0,
        };
        for tick in 1..=110u64 {
            let stamp = initial + tick * 4 * MS + tick % 3;
            let um = 20_000 + tick * 3000;
            let v = if tick % 2 == 0 { -160 } else { 160 };
            let wire = crate::slide_cdr::encode(stamp, um, v).unwrap();
            history.record(tick, stamp, um, v, &wire);
            s[..10].copy_from_slice(&[
                tick,
                stamp,
                um,
                v as u64,
                280,
                0,
                tick - 1,
                stamp - 4 * MS,
                stamp - 3 * MS,
                tick - 1,
            ]);
            if tick == 1 {
                continue;
            }
            for (d, x) in s[16..26].iter_mut().zip(wire.chunks_exact(8)) {
                *d = u64::from_le_bytes(x.try_into().unwrap());
            }
            for through in 0..=tick {
                let u = burst(
                    &s,
                    Credit {
                        through: through as u32,
                        ..credit
                    },
                    stamp + MS,
                    7,
                    [2, 4],
                    history,
                )
                .unwrap();
                let b = &u.data[..u.len];
                assert_eq!(&b[..4], b"A18!");
                assert_eq!(wire::crc(&b[..b.len() - 2]).to_le_bytes(), b[b.len() - 2..]);
                assert_eq!(wire::crc(&wire).to_le_bytes(), b[94..96]);
                assert_eq!(tick as u32, u32::from_le_bytes(b[4..8].try_into().unwrap()));
                let lag = tick.saturating_sub(through + 1).min(47) as usize;
                let rows = lag.min(10);
                assert_eq!((b[96] as usize, b[97] as usize), (rows, lag));
                assert_eq!(u.len, ((100 + 10 * rows + 15) / 16) * 16);
                assert!(b[98 + rows * 10..b.len() - 2].iter().all(|&x| x == 0));
                for (i, y) in b[98..98 + 10 * rows].chunks_exact(10).enumerate() {
                    let id = tick - lag as u64 + i as u64;
                    let at = initial + id * 4 * MS + id % 3;
                    let pos = 20000 + id * 3000;
                    let vel = if id % 2 == 0 { -160 } else { 160 };
                    let w = crate::slide_cdr::encode(at, pos, vel).unwrap();
                    assert_eq!(
                        (stamp - at) as u32,
                        u32::from_le_bytes(y[..4].try_into().unwrap())
                    );
                    let p = u32::from_le_bytes(y[4..8].try_into().unwrap());
                    assert_eq!(pos, (p % 524288) as u64);
                    assert_eq!(vel, (p / 524288) as i64 - 160);
                    assert_eq!(wire::crc(&w).to_le_bytes(), y[8..]);
                }
                if tick == 110 && [0, 99, 106, 109].contains(&through) {
                    println!("AIOS18 through={} bytes={:02x?}", through, b);
                }
            }
        }
        assert!(burst(
            &s,
            Credit {
                through: 111,
                ..credit
            },
            s[1],
            2,
            [2, 4],
            history
        )
        .is_none());
        assert!(burst(&s, credit, s[1] + 41 * MS, 2, [2, 4], history).is_none());
        for (stamp, p, v) in [
            (0, 23000, 0),
            (s[1], 30000, 1),
            (1, 12000, 0),
            (1, 30000, -161),
            (1, 30000, 161),
        ] {
            history.record(109, stamp, p, v, &[0; 80]);
            assert!(burst(
                &s,
                Credit {
                    through: 108,
                    ..credit
                },
                s[1],
                2,
                [2, 4],
                history
            )
            .is_none());
            assert!(burst(
                &s,
                Credit {
                    through: 109,
                    ..credit
                },
                s[1],
                2,
                [2, 4],
                history
            )
            .is_some());
        }
    }
}

#[cfg(test)]
mod archive_tests {
    use super::super::slide_cdr;
    use super::*;

    #[repr(C, align(4096))]
    struct Block([u8; 4096]);
    fn bytecode(state: u8) -> [u8; 12] {
        let mut b = [b'S', b'A', state, 1, 2, 3, 30, 0, 0, 0, 0, 0];
        let check = wire::crc(&b[..10]).to_le_bytes();
        b[10..].copy_from_slice(&check);
        b
    }
    fn row(t: u64) -> (u64, u64, i64, [u8; 80]) {
        let s = 1_999_999_995 + t * 4 * MS + t % 7;
        let p = if t % 2 == 0 { 480_000 } else { 20_000 };
        let v = if t % 3 == 0 { -160 } else { 160 };
        (s, p, v, slide_cdr::encode(s, p, v).unwrap())
    }
    fn fill(h: &History, last: u64) -> Stats {
        for k in 1..=last {
            let (s, p, v, c) = row(k);
            h.record(k, s, p, v, &c);
        }
        let (s, p, v, c) = row(last);
        let mut a = [0; REPORT_WORDS];
        a[..10].copy_from_slice(&[
            last,
            s,
            p,
            v as u64,
            412,
            0,
            last - 1,
            row(last - 1).0,
            s - 1000,
            last - 1,
        ]);
        a[26] = last - 1;
        for (dst, w) in a[16..26].iter_mut().zip(c.chunks_exact(8)) {
            *dst = u64::from_le_bytes(w.try_into().unwrap());
        }
        a
    }
    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }
    #[test]
    fn checked_credits_are_explicit_per_packet_and_stop_only() {
        for state in [0, 1, 7, 255] {
            let b = bytecode(state);
            let mut decoder = Decoder::new();
            let credit = b.into_iter().find_map(|c| decoder.push(c)).unwrap();
            assert_eq!(
                credit,
                Credit {
                    state,
                    nonce: 0x30201,
                    through: 30
                }
            );
            assert!(decoder.extended());
            assert_eq!(decoder.subscribed(), state != 255);
            assert_eq!(decoder.finish_requested(), state == 255);
            assert!(decoder.push(1).is_none());
            assert!(!decoder.extended());
            for bit in 0..96 {
                let mut bad = b;
                bad[bit / 8] ^= 1 << (bit % 8);
                let mut decoder = Decoder::new();
                assert!(bad.into_iter().find_map(|c| decoder.push(c)).is_none());
                assert!(!decoder.extended());
            }
        }
        for state in 8..255 {
            let mut decoder = Decoder::new();
            assert!(bytecode(state)
                .into_iter()
                .find_map(|c| decoder.push(c))
                .is_none());
        }
        let mut decoder = Decoder::new();
        for v in [b'A', b'9', b'8', b'A'] {
            let mut b = bytecode(4);
            b[1] = v;
            let crc = wire::crc(&b[..10]);
            b[10..].copy_from_slice(&crc.to_le_bytes());
            assert!(b.into_iter().find_map(|x| decoder.push(x)).is_some());
            assert_eq!(decoder.extended(), v == b'A');
        }
    }
    #[test]
    fn same_current_report_with_a_distinct_bounded_recovery_range() {
        let mut block = Block([0; 4096]);
        let h = unsafe { History::mapped(block.0.as_mut_ptr() as usize, 4096) }.unwrap();
        let s = fill(h, 312);
        for behind in 0..=312 {
            let cursor = 312 - behind;
            let c = Credit {
                state: 1,
                nonce: 88771,
                through: cursor,
            };
            let mut pending = Some(c);
            let now = s[1] + 300;
            let packet = take_archive(&mut pending, &s, 1, now, 12, [2, 4], h).unwrap();
            assert!(pending.is_none());
            let orig = burst(&s, c, now, 12, [2, 4], h).unwrap();
            assert_eq!(&packet.data[4..96], &orig.data[4..96]);
            assert_eq!(orig.data[97], behind.saturating_sub(1).min(47) as u8);
            let b = &packet.data[..packet.len];
            assert_eq!(&b[..4], b"A24!");
            let back = behind.saturating_sub(1).min(143) as usize;
            let count = back.min(10);
            assert_eq!((b[97] as usize, b[96] as usize), (back, count));
            assert_eq!(b.len(), (100 + count * 10).next_multiple_of(16));
            assert!(b.len() <= 208 && b[98 + count * 10..b.len() - 2].iter().all(|x| *x == 0));
            assert_eq!(
                &b[b.len() - 2..],
                &wire::crc(&b[..b.len() - 2]).to_le_bytes()
            );
            for (i, x) in b[98..98 + count * 10].chunks_exact(10).enumerate() {
                let (stamp, p, v, data) = row((312 - back + i) as u64);
                assert_eq!(
                    u32::from_le_bytes(x[..4].try_into().unwrap()) as u64,
                    s[1] - stamp
                );
                let w = u32::from_le_bytes(x[4..8].try_into().unwrap());
                assert_eq!(((w & 524287) as u64, (w >> 19) as i64 - 160), (p, v));
                assert_eq!(&x[8..], &wire::crc(&data).to_le_bytes());
            }
            if [0, 1, 10, 11, 12, 48, 49, 64, 110, 143, 144, 145, 312].contains(&behind) {
                println!("A24_REC {cursor} {}", hex(b));
            }
        }
        let (stamp, p, v, c) = row(313);
        h.record(313, stamp, p, v, &c);
        let credit = Credit {
            state: 0,
            nonce: 7,
            through: 168,
        };
        let mut a = Some(credit);
        assert!(take_archive(&mut a, &s, 0, s[1] + 20, 12, [2, 4], h).is_none());
        assert_eq!(a, Some(credit));
    }

    #[test]
    fn stop_suffix_round_trips_and_stays_within_the_four_write_budget() {
        let mut block = Block([0; 4096]);
        let h = unsafe { History::mapped(block.0.as_mut_ptr() as usize, 4096) }.unwrap();
        fill(h, 312);
        let mut f = ArchiveEnd::new();
        for behind in [0, 1, 48, 49, 64, 95, 96, 97, 143, 144, 145, 312] {
            let cut = 312 - behind;
            let stop = Credit {
                state: 255,
                nonce: 88771,
                through: cut,
            };
            let n = behind.min(144) as usize;
            assert_eq!(f.capture_profile(stop, 312, h, true), Some(n));
            let mut b = Vec::new();
            let mut offset = 0;
            f.flush(1, &[], &mut offset, |_| panic!("unarmed"));
            f.arm(MS);
            for k in 1..=128 {
                let mut writes = 0;
                f.flush((k + 2) * MS, &[], &mut offset, |x| {
                    writes += 1;
                    if writes == 2 {
                        return false;
                    }
                    assert_eq!(x.len(), 16);
                    b.extend_from_slice(x);
                    true
                });
                assert!(writes <= 2);
            }
            assert_eq!(b.len(), (18 + 14 * n).next_multiple_of(16));
            assert!(b.len() <= 2048);
            assert_eq!(&b[..4], b"F24!");
            assert_eq!(b[7] as usize, n);
            assert_eq!(
                &b[b.len() - 2..],
                &wire::crc(&b[..b.len() - 2]).to_le_bytes()
            );
            for (i, x) in b[16..16 + n * 14].chunks_exact(14).enumerate() {
                let (stamp, p, v, data) = row((313 - n + i) as u64);
                assert_eq!(u64::from_le_bytes(x[..8].try_into().unwrap()), stamp);
                let w = u32::from_le_bytes(x[8..12].try_into().unwrap());
                assert_eq!(((w & 524287) as u64, (w >> 19) as i64 - 160), (p, v));
                assert_eq!(&x[12..], &wire::crc(&data).to_le_bytes());
            }
            assert!(b[16 + 14 * n..b.len() - 2].iter().all(|x| *x == 0));
            println!("F24_REC {cut} {}", hex(&b));
            let small = EndFeed::new().capture_profile(stop, 312, h, true);
            if n > 48 && b.len() > END_CAP {
                assert_eq!(small, None);
            }
            let normal = f.capture(stop, 312, h).unwrap();
            assert_eq!(normal, n.min(48));
            assert_eq!(&f.bytes[..4], b"F20!");
        }
        let stop = Credit {
            state: 255,
            nonce: 14,
            through: 30,
        };
        assert_eq!(f.capture_profile(stop, 312, h, true), Some(144));
        f.arm(MS);
        f.flush(351 * MS, &[], &mut 0, |_| panic!("expired"));
        assert_eq!(f.sent, 0);
    }
}
