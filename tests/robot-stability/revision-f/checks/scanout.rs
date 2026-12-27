//! Tests the same no_std chain used by the virtual desktop, with an
//! independent full-frame reference and no access to ports or devices.
#[path = "../source/kernel/src/desktop/scanout.rs"]
mod scanout;
use scanout::{allowed, requested, Chain, Device, Rect, FRAME, HEIGHT, PAGES, WIDTH};

const PCI: [u32; 4] = [0x11111234, 7, 0x03000002, 0x80000008];
const MODE: [u16; 11] = [0xb0c5, 1280, 800, 32, 0x41, 0, 1280, 3276, 0, 0, 256];
const ALL: Rect = Rect(0, 0, WIDTH, HEIGHT);
const WORDS: usize = WIDTH * HEIGHT;

#[test]
fn explicit_flag_only() {
    for input in [b"page-v1".as_slice(), b"page-v1\0"] {
        assert!(requested(input));
        for i in 0..input.len() {
            let mut changed = input.to_vec();
            changed[i] ^= 1;
            assert!(!requested(&changed));
        }
    }
    for bad in [
        b"".as_slice(),
        b"page-v",
        b"page-v1\0\0",
        b"page-v2",
        b"Page-v1",
        b" page-v1",
    ] {
        assert!(!requested(bad));
    }
}

#[test]
fn mode_and_extent_are_exact() {
    assert!(allowed(PCI, MODE));
    assert_eq!(FRAME, 4096000);
    assert_eq!(PAGES, 3);
    for (i, x) in [
        (0, 0),
        (0, 0x11101234),
        (1, 1),
        (1, 2),
        (2, 0x02000002),
        (3, 0),
        (3, 0x8000000c),
        (3, 0x80000001),
        (3, 0x81000008),
    ] {
        let mut pci = PCI;
        pci[i] = x;
        assert!(!allowed(pci, MODE));
    }
    for (i, x) in [
        (0, 0),
        (0, 0xb0c6),
        (1, 800),
        (2, 600),
        (3, 24),
        (4, 0),
        (4, 3),
        (6, 1312),
        (7, 3199),
        (8, 1),
        (9, 1),
        (10, 249),
        (10, 512),
    ] {
        let mut regs = MODE;
        regs[i] = x;
        assert!(!allowed(PCI, regs));
    }
}

struct Mock {
    expected: Vec<u32>,
    pages: [Vec<u32>; PAGES],
    y: u16,
    fail_copy: bool,
    reject: bool,
    pixels: usize,
    selects: usize,
}
impl Mock {
    fn new() -> Self {
        Self {
            expected: (0..WORDS as u32).collect(),
            pages: core::array::from_fn(|_| vec![u32::MAX; WORDS + 5]),
            y: 0,
            fail_copy: false,
            reject: false,
            pixels: 0,
            selects: 0,
        }
    }
    fn paint(&mut self, Rect(x, y, w, h): Rect, value: u32) {
        for line in y..y + h {
            let start = line * WIDTH + x;
            self.expected[start..start + w].fill(value);
        }
    }
    fn visible(&self) -> &[u32] {
        &self.pages[self.y as usize / HEIGHT - 1][..WORDS]
    }
}
impl Device for Mock {
    fn visible_y(&mut self) -> u16 {
        self.y
    }
    fn copy(&mut self, page: usize, Rect(x, y, w, h): Rect) -> usize {
        assert!((1..=3).contains(&page));
        assert_ne!(self.y as usize, page * HEIGHT);
        assert!(x + w <= WIDTH && y + h <= HEIGHT && w > 0 && h > 0);
        let dest = &mut self.pages[page - 1];
        for line in y..y + h {
            let i = line * WIDTH + x;
            if self.fail_copy {
                self.fail_copy = false;
                dest[i] = self.expected[i];
                self.pixels += 1;
                return 1;
            }
            dest[i..i + w].copy_from_slice(&self.expected[i..i + w]);
        }
        self.pixels += w * h;
        w * h
    }
    fn select_y(&mut self, y: u16) {
        assert!(matches!(y, 800 | 1600 | 2400));
        assert_ne!(self.y, y);
        let page = &self.pages[y as usize / HEIGHT - 1];
        assert!(
            page[..WORDS] == self.expected,
            "incomplete display at flip {}",
            self.selects
        );
        assert_eq!(&page[WORDS..], &[u32::MAX; 5]);
        self.selects += 1;
        if !self.reject {
            self.y = y;
        }
    }
}

#[test]
fn no_initial_partial_page_or_reused_stale_tiles() {
    let mut d = Mock::new();
    let mut c = Chain::new();
    let mut seed = 0xbad5eedu32;
    let mut rnd = |n: usize| {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        ((seed >> 6) as usize) % n
    };
    for frame in 0..600 {
        let mut rects = vec![];
        if frame % 107 == 3 {
            rects.push(ALL);
        }
        if frame % 5 == 0 {
            rects.push(Rect(1279, 799, 1, 1));
        }
        if frame % 7 == 0 {
            rects.push(Rect(0, 0, WIDTH, 1));
        }
        if frame % 13 == 0 {
            rects.push(Rect(19, 15, 2, 2));
        }
        if frame % 2 == 1 {
            rects.push(Rect(372, 315, 192, 128));
        }
        for _ in 0..1 + rnd(12) {
            let x = rnd(WIDTH);
            let y = rnd(HEIGHT);
            rects.push(Rect(
                x,
                y,
                1 + rnd((WIDTH - x).min(271)),
                1 + rnd((HEIGHT - y).min(94)),
            ));
        }
        let mut count = 0;
        for (i, &r) in rects.iter().enumerate() {
            d.paint(r, (frame as u32 + 1) * 32 + i as u32);
            count += r.2 * r.3;
        }
        if frame % 19 == 4 {
            let old = d.visible().to_vec();
            d.fail_copy = true;
            assert_eq!(c.submit(rects.iter().copied(), count, &mut d), None);
            assert!(d.visible() == old);
            assert_eq!(d.selects, frame);
            // Additional latest input arriving between a torn copy and its retry.
            let r = Rect(0, 799, 1, 1);
            d.paint(r, 0x1234);
            rects.clear();
            rects.push(r);
            count = 1;
        }
        assert_eq!(
            c.submit(rects.into_iter(), count, &mut d),
            Some(frame % 3 + 1)
        );
        assert!(d.visible() == d.expected);
    }
    assert_eq!(d.selects, 600);
    assert!(d.pixels < WORDS * 240);
    println!(
        "600 full-screen comparisons, 32 short writes, {} repaired pixels",
        d.pixels
    );
}

#[test]
fn camera_and_status_are_always_one_publication() {
    let mut d = Mock::new();
    let mut c = Chain::new();
    let camera = Rect(341, 333, 192, 128);
    let stamp = Rect(624, 227, 112, 17);
    let counter = Rect(904, 611, 77, 18);
    for i in 0..120u32 {
        let mut rects = vec![counter];
        d.paint(counter, i);
        if i % 3 == 0 {
            d.paint(camera, 816 + i / 3);
            d.paint(stamp, 816 + i / 3);
            rects.extend([camera, stamp]);
        }
        let n = rects.iter().map(|r| r.2 * r.3).sum();
        assert!(c.submit(rects.into_iter(), n, &mut d).is_some());
        let v = d.visible();
        let stamp_value = v[227 * WIDTH + 624];
        assert_eq!(stamp_value, 816 + i / 3);
        for y in 333..333 + 128 {
            assert!(v[y * WIDTH + 341..y * WIDTH + 341 + 192]
                .iter()
                .all(|&p| p == stamp_value));
        }
    }
    assert!(d.pixels < WORDS * 12);
}

#[test]
fn invalid_damage_never_transfers() {
    let mut d = Mock::new();
    let mut c = Chain::new();
    for r in [
        Rect(0, 0, 0, 1),
        Rect(1, 1, 2, 0),
        Rect(0, 799, 1, 2),
        Rect(1279, 0, 2, 1),
        Rect(usize::MAX, 0, 2, 2),
        Rect(0, 1, 1, usize::MAX),
        Rect(0, 0, WIDTH, HEIGHT + 1),
    ] {
        assert_eq!(c.submit([r].into_iter(), 1, &mut d), None);
    }
    assert_eq!(c.submit([ALL].into_iter(), 1, &mut d), None);
    assert_eq!(c.submit([].into_iter(), 0, &mut d), None);
    assert_eq!((d.pixels, d.selects), (0, 0));
}

#[test]
fn no_writes_after_unconfirmed_or_foreign_offset() {
    for mismatch in [false, true] {
        let mut d = Mock::new();
        let mut c = Chain::new();
        assert_eq!(c.submit([ALL].into_iter(), WORDS, &mut d), Some(1));
        d.reject = true;
        if mismatch {
            d.y = 3 * 800;
        }
        assert_eq!(c.submit([ALL].into_iter(), WORDS, &mut d), None);
        let seen = (d.pixels, d.selects);
        assert_eq!(seen, if mismatch { (WORDS, 1) } else { (2 * WORDS, 2) });
        d.y = 800;
        d.reject = false;
        for _ in 0..5 {
            assert_eq!(c.submit([ALL].into_iter(), WORDS, &mut d), None);
        }
        assert_eq!(seen, (d.pixels, d.selects));
    }
}
