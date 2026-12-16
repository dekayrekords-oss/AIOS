// BOOT-FRAGMAP v3 host harness: fragmented extent capacity and publication.
// Static-only: drives the REAL insert_coalesced, capture_phys_ranges (pmm.rs),
// top_address (memory.rs), descriptor_end / MAX_DESCRIPTORS (memory.rs) and
// PhysRange / MAX_PHYS_RANGES (mm/mod.rs), extracted verbatim by the workflow.
// Only Kind classification, the MemoryDb adapter, info! and the publish sink
// are host-side; the firmware/reserved filtering is the real production code.
// No lint-suppression attributes: every extracted item is exercised by
// the real captured code (including PhysRange::pages).

const PAGE_SIZE: u64 = 4096;
const LOW: u64 = 1 << 31;

#[derive(Clone, Copy)]
enum Kind {
    Ram,
    Firmware,
    Reserved,
}
mod memory {
    use super::{Kind, PAGE_SIZE};
    include!("bf_descriptor_limit.rs");
    pub fn is_usable(t: Kind) -> bool {
        matches!(t, Kind::Ram)
    }
    pub fn is_firmware_data(t: Kind) -> bool {
        matches!(t, Kind::Firmware)
    }
}
struct Entry {
    phys_start: u64,
    page_count: u64,
    ty: Kind,
}
use memory::{descriptor_end, is_usable};
struct MemoryDb {
    entries: Vec<Entry>,
    len: usize,
}
impl MemoryDb {
    fn new(entries: Vec<Entry>) -> Self {
        Self {
            len: entries.len(),
            entries,
        }
    }
    fn entries(&self) -> &[Entry] {
        &self.entries
    }
}
macro_rules! info {
    ($($arg:tt)*) => {
        let _ = format_args!($($arg)*);
    };
}
thread_local! {
    static OUTPUT: std::cell::RefCell<Option<Vec<(u64, u64)>>> = const { std::cell::RefCell::new(None) };
}
fn set_phys_ranges(ranges: &[PhysRange]) -> bool {
    OUTPUT.with(|o| {
        assert!(o
            .replace(Some(ranges.iter().map(|r| (r.start, r.end)).collect()))
            .is_none());
    });
    true
}
fn entry(start: u64, end: u64, ty: Kind) -> Entry {
    assert_eq!((end - start) % PAGE_SIZE, 0);
    Entry {
        phys_start: start,
        page_count: (end - start) / PAGE_SIZE,
        ty,
    }
}

// Real top_address impl, PhysRange/MAX_PHYS_RANGES, insert_coalesced and
// capture_phys_ranges are appended here by the workflow.

#[test]
fn fragmented_extent_map_accepts_127_islands_after_low_window() {
    // 1 low-window extent + 127 discontiguous high islands = 128 extents.
    // Firmware and Reserved descriptors exercise the real type filter: an
    // adjacent Firmware page coalesces into the last island, and a Reserved
    // page is discarded, so neither adds an extent. Input is deliberately
    // unsorted; real capture_phys_ranges sorts it.
    let high = LOW * 2;
    let p = PAGE_SIZE;
    let mut parts: Vec<Entry> = (0..127)
        .map(|i| entry(high + 2 * i * p, high + 2 * i * p + p, Kind::Ram))
        .collect();
    parts.push(entry(high + 253 * p, high + 254 * p, Kind::Firmware));
    parts.push(entry(high + 255 * p, high + 256 * p, Kind::Reserved));
    parts.reverse();
    assert!(capture_phys_ranges(&MemoryDb::new(parts)));
    let ranges = OUTPUT.with(|o| o.take().expect("published ranges"));
    assert_eq!(ranges.len(), 128);
    assert_eq!(ranges[0], (0, LOW));
    assert_eq!(ranges[127], (high + 252 * p, high + 254 * p));
}

#[test]
fn fragmented_extent_map_refuses_129_islands_without_publication() {
    // 1 low-window extent + 128 discontiguous high islands = 129 extents.
    let high = LOW * 2;
    let p = PAGE_SIZE;
    let parts: Vec<Entry> = (0..128)
        .map(|i| entry(high + 2 * i * p, high + 2 * i * p + p, Kind::Ram))
        .collect();
    assert!(!capture_phys_ranges(&MemoryDb::new(parts)));
    OUTPUT.with(|o| assert!(o.borrow().is_none(), "must not publish a partial extent table"));
}
