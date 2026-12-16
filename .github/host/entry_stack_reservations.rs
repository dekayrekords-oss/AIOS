// Appended to the unchanged reservations fixture and real allocator extraction.
#[test]
fn entry_image_reservation_covers_guard_and_body() {
    let mut fa = FrameAlloc {
        free: Box::leak(Box::new([0; 4])),
        regions: vec![(64 * PAGE_SIZE, 64)], total: 64, allocated: 0,
        bitmap_pages: 1, reserved: Vec::new(),
    };
    fa.mark_free(64 * PAGE_SIZE, 64, true);
    // A full image extent containing one guard and a 32-page body.
    fa.reserve_range(64 * PAGE_SIZE, 33);
    assert_eq!(fa.free_pages(), 31);
    fa.reserve_range(64 * PAGE_SIZE, 33);
    assert_eq!(fa.free_pages(), 31);
    // A guard outside the pool is recorded but does not touch its bitmap.
    fa.reserve_range(300 * PAGE_SIZE, 1);
    assert_eq!(fa.free_pages(), 31);
    assert!(fa.overlaps_reserved(300 * PAGE_SIZE, 1));
    for _ in 0..31 {
        let frame = fa.allocate(1).unwrap();
        assert!(frame.start >= 97 * PAGE_SIZE && frame.start < 128 * PAGE_SIZE);
    }
    assert!(fa.allocate(1).is_none());
}
