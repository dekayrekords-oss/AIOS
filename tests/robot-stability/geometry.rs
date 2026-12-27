
// The expanded pixel proof must not change how the controller treats a box.
// Compute the expected answer by intersecting a per-column independent mask.
#[test]
fn preserve_every_valid_box_policy() {
    let mut tested = 0u64;
    let mut held = 0u64;
    for label in 1..=12u64 {
        let mut strip = [false; W];
        for col in &mut strip[36..60] {
            *col = true;
        }
        if label == 2 || label == 3 {
            strip[31..36].fill(true);
            strip[60..65].fill(true);
        }
        for x in 2..W - 4 {
            for right in (x+3)..=W-2 {
                let blocked = strip[x..right].iter().any(|hit| *hit);
                let expected = if blocked { (0, BLOCKED) } else { (CRAWL, SIDE) };
                for y in 2..H - 4 {
                    for bottom in (y+3)..=H-2 {
                        let rect = Box2 { x: x as u8, y: y as u8, w: (right-x) as u8, h: (bottom-y) as u8 };
                        let pred = Prediction { rect, label, score: 1 + tested % 100 };
                        assert!(pred.valid());
                        assert_eq!(limit(std::hint::black_box(pred)), expected);
                        tested += 1;
                        held += u64::from(blocked);
                    }
                }
            }
        }
    }
    assert_eq!(tested, 12 * (90 * 91 / 2) * (58 * 59 / 2));
    assert!(held > 0 && held < tested);
    println!("GEOMETRY valid_boxes={tested} held={held} crawl={} changed=0", tested-held);
}
