// The runner appends the actual pool methods. Only the initial bitmap,
// descriptors, and log sink are synthetic. Never touch physical memory.
const PAGE_SIZE: u64 = 4096;
macro_rules! info { ($($arg:tt)*) => { let _ = format_args!($($arg)*); } }

fn pool() -> FrameAlloc {
    // Free frames 60..68 cross a word boundary. Frames 68..72 form a hole.
    let mut fa = FrameAlloc {
        free: Box::leak(Box::new([0; 2])),
        regions: vec![(60 * PAGE_SIZE, 8), (72 * PAGE_SIZE, 4)],
        total: 12,
        allocated: 0,
        bitmap_pages: 1,
        reserved: Vec::new(),
    };
    fa.mark_free(60 * PAGE_SIZE, 8, true);
    fa.mark_free(72 * PAGE_SIZE, 4, true);
    fa
}
#[test]
fn overlap_holes_and_duplicate_reservations_charge_once() {
    let mut fa = pool();
    fa.reserve_range(63 * PAGE_SIZE, 11);
    assert_eq!(fa.free_pages(), 5);
    fa.reserve_range(63 * PAGE_SIZE, 11);
    fa.reserve_range(61 * PAGE_SIZE, 5);
    fa.reserve_range(68 * PAGE_SIZE, 4);
    fa.reserve_range(200 * PAGE_SIZE, 9);
    assert_eq!(fa.free_pages(), 3);
    assert_eq!(fa.allocated_pages(), 9);
    assert_eq!(fa.free.iter().map(|w| w.count_ones()).sum::<u32>(), 3);
}
#[test]
fn reserved_free_refused_before_mutation() {
    let mut fa = pool();
    let start = fa.allocate(3).unwrap();
    fa.reserve_range(start.start + PAGE_SIZE, 1);
    assert_eq!(fa.free_pages(), 9);
    let before = fa.free.to_vec();
    assert_eq!(FrameAllocator::free(&mut fa, start, 3), Err(FrameError::Reserved));
    assert_eq!(fa.free, before.as_slice());
    assert_eq!(fa.free_pages(), 9);
    FrameAllocator::free(&mut fa, start, 1).unwrap();
    assert_eq!(fa.free_pages(), 10);
}
#[test]
fn headroom_uses_only_available_frames() {
    let mut fa = pool();
    fa.reserve_range(60 * PAGE_SIZE + 1, 2);
    assert_eq!(fa.free_pages(), 9);
    assert_eq!(allocate_reserving(&mut fa, 2, 8, |_, _| panic!("must refuse first")),
        Err(ReserveRefusal::Headroom));
    let frame = allocate_reserving(&mut fa, 2, 7, FrameAllocator::allocate).unwrap();
    assert_eq!(frame.start, 63 * PAGE_SIZE);
    assert_eq!(fa.free_pages(), 7);
}

#[test]
fn bitmap_reservation_is_charged_once_and_skipped() {
    let mut fa = pool();
    let pages = fa.bitmap_pages;
    assert_eq!(pages, (core::mem::size_of_val(&*fa.free) as u64).div_ceil(PAGE_SIZE));
    let first = 60 * PAGE_SIZE;
    let before = fa.free_pages();
    fa.reserve_range(first, pages);
    fa.reserve_range(first, pages);
    assert_eq!(fa.free_pages(), before - pages);
    let allocated = fa.allocate(1).unwrap();
    assert_eq!(allocated.start, first + pages * PAGE_SIZE);
    assert_eq!(fa.free_pages(), before - pages - 1);
}
