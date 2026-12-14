// The runner supplies the kernel's actual PhysRange and capture_phys_ranges.
// Simulate memory classifications, descriptor input, logging and publication.
// No UEFI calls, hardware, page tables or firmware are used by this host test.
const PAGE_SIZE: u64 = 4096;
const LOW: u64 = 1 << 31;
#[derive(Clone, Copy)]
enum Kind { Ram, Firmware, Reserved }
mod memory {
    use super::Kind;
    pub fn is_usable(t: Kind) -> bool { matches!(t, Kind::Ram) }
    pub fn is_firmware_data(t: Kind) -> bool { matches!(t, Kind::Firmware) }
}
struct Entry { phys_start: u64, page_count: u64, ty: Kind }
struct MemoryDb(Vec<Entry>);
impl MemoryDb {
    fn entries(&self) -> &[Entry] { &self.0 }
    fn top_address(&self) -> u64 {
        self.0.iter().filter(|e| memory::is_usable(e.ty))
            .map(|e| e.phys_start + e.page_count * PAGE_SIZE).max().unwrap_or(0)
    }
}
macro_rules! info { ($($arg:tt)*) => { let _ = format_args!($($arg)*); } }
thread_local! {
    static OUTPUT: std::cell::RefCell<Option<Vec<PhysRange>>> = const { std::cell::RefCell::new(None) };
}
fn set_phys_ranges(ranges: &[PhysRange]) {
    OUTPUT.with(|o| assert!(o.replace(Some(ranges.to_vec())).is_none()));
}
fn capture(entries: Vec<Entry>) -> Vec<(u64,u64)> {
    capture_phys_ranges(&MemoryDb(entries));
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
