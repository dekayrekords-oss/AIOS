// The runner supplies the kernel's actual PhysRange and capture_phys_ranges.
// Simulate memory classifications, descriptor input, logging and publication.
// No UEFI calls, hardware, page tables or firmware are used by this host test.
const PAGE_SIZE: u64 = 4096;
const LOW: u64 = 1 << 31;
#[derive(Clone, Copy)]
enum Kind { Ram, Firmware, Reserved }
mod memory {
    use super::{Kind, PAGE_SIZE};
    include!("descriptor_limit.rs");
    pub fn is_usable(t: Kind) -> bool { matches!(t, Kind::Ram) }
    pub fn is_firmware_data(t: Kind) -> bool { matches!(t, Kind::Firmware) }
}
struct Entry { phys_start: u64, page_count: u64, ty: Kind }
use memory::{descriptor_end, is_usable};
struct MemoryDb { entries: Vec<Entry>, len: usize }
impl MemoryDb {
    fn new(entries: Vec<Entry>) -> Self { Self { len: entries.len(), entries } }
    fn entries(&self) -> &[Entry] { &self.entries }
}
macro_rules! info { ($($arg:tt)*) => { let _ = format_args!($($arg)*); } }
thread_local! {
    static OUTPUT: std::cell::RefCell<Option<Vec<PhysRange>>> = const { std::cell::RefCell::new(None) };
}
fn set_phys_ranges(ranges: &[PhysRange]) -> bool {
    OUTPUT.with(|o| assert!(o.replace(Some(ranges.to_vec())).is_none()));
    true
}
fn capture(entries: Vec<Entry>) -> Vec<(u64,u64)> {
    assert!(capture_phys_ranges(&MemoryDb::new(entries)));
    OUTPUT.with(|o| o.take().expect("no published ranges"))
        .into_iter().map(|r| (r.start,r.end)).collect()
}
fn entry(start: u64, end: u64, ty: Kind) -> Entry {
    assert_eq!((end-start)%PAGE_SIZE, 0);
    Entry { phys_start:start, page_count:(end-start)/PAGE_SIZE, ty }
}
#[test]
fn crossing_keeps_high_tail() {
    let end = LOW + (1 << 30);
    assert_eq!(capture(vec![entry(0x10_0000,end,Kind::Ram)]), vec![(0,end)],
        "allocator-owned tail is absent");
}
#[test]
fn two_gib_boundary_matrix() {
    for before in 0..=32 {
        for after in 0..=32 {
            let start = LOW-before*PAGE_SIZE;
            let end = LOW+after*PAGE_SIZE;
            assert_eq!(capture(vec![entry(start,end,Kind::Ram)]), vec![(0,end)]);
        }
    }
}
#[test]
fn unsorted_descriptors_preserve_real_holes() {
    let high = 2*LOW;
    let p = PAGE_SIZE;
    assert_eq!(capture(vec![
        entry(high+2*p,high+4*p,Kind::Ram),
        entry(LOW,high,Kind::Reserved),
        entry(high,high+p,Kind::Firmware),
        entry(high+p,high+2*p,Kind::Ram),
        entry(0x10_0000,LOW,Kind::Ram),
    ]), vec![(0,LOW),(high,high+4*p)]);
}
fn islands(n: u64) -> Vec<Entry> {
    (0..n).map(|i| {
        let start = LOW*2 + 2*i*PAGE_SIZE;
        entry(start, start+PAGE_SIZE, Kind::Ram)
    }).collect()
}
#[test]
fn exactly_128_ranges_with_low_window() {
    let mut parts = islands(127);
    parts.reverse();
    let ranges = capture(parts);
    assert_eq!(ranges.len(), 128);
    assert_eq!(ranges[0], (0, LOW));
    for (i, &(start,end)) in ranges[1..].iter().enumerate() {
        assert_eq!(start, LOW*2 + 2*i as u64*PAGE_SIZE);
        assert_eq!(end, start+PAGE_SIZE);
    }
}
#[test]
fn refuses_129_distinct_ranges_without_publishing() {
    assert!(!capture_phys_ranges(&MemoryDb::new(islands(128))));
    OUTPUT.with(|o| assert!(o.borrow().is_none()));
}
#[test]
fn late_bridge_at_capacity_recovers_a_slot() {
    let mut parts = islands(127);
    let high = LOW*2;
    parts.push(entry(high+PAGE_SIZE,high+2*PAGE_SIZE,Kind::Ram));
    parts.push(entry(high+254*PAGE_SIZE,high+255*PAGE_SIZE,Kind::Ram));
    let ranges = capture(parts);
    assert_eq!(ranges.len(),128);
    assert_eq!(ranges[1], (high,high+3*PAGE_SIZE));
    assert_eq!(ranges[127], (high+254*PAGE_SIZE,high+255*PAGE_SIZE));
}
#[test]
fn contiguous_firmware_map_is_order_independent() {
    // Disjoint, adjacent descriptors. Even pages precede the gaps they flank.
    let high = LOW*2;
    let parts = (0..256).step_by(2).chain((1..256).step_by(2))
        .map(|i| entry(high+i*PAGE_SIZE,high+(i+1)*PAGE_SIZE,Kind::Ram)).collect();
    assert_eq!(capture(parts),vec![(0,LOW),(high,high+256*PAGE_SIZE)]);
}

#[test]
fn overflow_refuses_publication() {
    for bad in [
        Entry { phys_start: LOW, page_count: u64::MAX / PAGE_SIZE + 1, ty: Kind::Ram },
        Entry { phys_start: u64::MAX - PAGE_SIZE + 1, page_count: 1, ty: Kind::Ram },
        Entry { phys_start: LOW, page_count: u64::MAX / PAGE_SIZE, ty: Kind::Firmware },
    ] {
        let db = MemoryDb::new(vec![entry(0, 2 * LOW, Kind::Ram), bad]);
        assert!(!capture_phys_ranges(&db));
        OUTPUT.with(|o| assert!(o.borrow().is_none()));
    }
}
#[test]
fn repeated_overlapping_entries_are_coalesced() {
    for i in 0..4 {
        let h = 2 * LOW;
        let p = PAGE_SIZE;
        let mut entries = vec![entry(h,h+3*p,Kind::Ram),entry(h+p,h+2*p,Kind::Ram),
            entry(h,h+3*p,Kind::Ram),entry(h+2*p,h+4*p,Kind::Ram)];
        entries.rotate_left(i);
        assert_eq!(capture(entries), vec![(0, LOW), (h, h+4*p)]);
    }
}

#[test]
fn firmware_starts_at_usable_top() {
    let top = 2 * LOW;
    assert_eq!(capture(vec![entry(0, top, Kind::Ram),
        entry(top, top + PAGE_SIZE, Kind::Firmware)]), vec![(0, top + PAGE_SIZE)]);
}

#[test]
fn firmware_starts_above_usable_top() {
    let high = 2 * LOW;
    assert_eq!(capture(vec![entry(0, LOW, Kind::Ram),
        entry(high, high + PAGE_SIZE, Kind::Firmware)]),
        vec![(0, LOW), (high, high + PAGE_SIZE)]);
}

#[test]
fn high_firmware_overflow_refuses_publication() {
    let db = MemoryDb::new(vec![entry(0, LOW, Kind::Ram),
        Entry { phys_start: u64::MAX - PAGE_SIZE + 1, page_count: 1, ty: Kind::Firmware }]);
    assert!(!capture_phys_ranges(&db));
    OUTPUT.with(|o| assert!(o.borrow().is_none()));
}

#[test]
fn high_firmware_preserves_a_reserved_gap() {
    let h = 2 * LOW;
    let p = PAGE_SIZE;
    assert_eq!(capture(vec![entry(0, LOW, Kind::Ram),
        entry(h, h+p, Kind::Firmware), entry(h+p, h+2*p, Kind::Reserved),
        entry(h+2*p, h+3*p, Kind::Firmware)]),
        vec![(0, LOW), (h, h+p), (h+2*p, h+3*p)]);
}

#[test]
fn adjacent_ram_and_firmware_coalesce() {
    let h = 2 * LOW;
    let p = PAGE_SIZE;
    assert_eq!(capture(vec![entry(0, LOW, Kind::Ram), entry(h, h+p, Kind::Ram),
        entry(h+p, h+2*p, Kind::Firmware), entry(h+2*p, h+3*p, Kind::Firmware)]),
        vec![(0, LOW), (h, h+3*p)]);
}

#[test]
fn high_firmware_all_input_permutations_match() {
    let h = 2 * LOW;
    let p = PAGE_SIZE;
    let parts = [(0, LOW, Kind::Ram), (h, h+p, Kind::Firmware),
        (h+p, h+2*p, Kind::Reserved), (h+2*p, h+3*p, Kind::Firmware)];
    let mut checked = 0;
    for a in 0..4 { for b in 0..4 { for c in 0..4 { for d in 0..4 {
        if a == b || a == c || a == d || b == c || b == d || c == d { continue; }
        let entries = [a,b,c,d].iter().map(|&i| {
            let (start,end,ty) = parts[i]; entry(start,end,ty)
        }).collect();
        assert_eq!(capture(entries), vec![(0, LOW), (h, h+p), (h+2*p, h+3*p)]);
        checked += 1;
    }}}}
    assert_eq!(checked, 24);
}
