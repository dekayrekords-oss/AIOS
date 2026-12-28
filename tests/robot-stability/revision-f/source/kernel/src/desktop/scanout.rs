//! Bounded damage history for three offscreen standard-VGA pages. Page zero
//! belongs to firmware. The caller serializes updates with the compositor.
pub const WIDTH: usize = 1280;
pub const HEIGHT: usize = 800;
pub const FRAME: usize = WIDTH * HEIGHT * 4;
pub const PAGES: usize = 3;
pub const BASE: u64 = 0x8000_0000;
const TILE_W: usize = 20;
const TILE_H: usize = 16;
const ROWS: usize = HEIGHT / TILE_H;
const _: () = assert!(WIDTH == TILE_W * 64 && HEIGHT == ROWS * TILE_H);

pub fn requested(bytes: &[u8]) -> bool {
    matches!(bytes, b"page-v1" | b"page-v1\0")
}

/// Exact emulator profile. No BAR size probing, mode setting or PCI writes.
pub fn allowed(pci: [u32; 4], regs: [u16; 11]) -> bool {
    let [id, command, class, bar] = pci;
    let [vbe, w, h, bpp, enable, _, stride, lines, x, y, blocks] = regs;
    id == 0x1111_1234
        && command & 3 == 3
        && class >> 8 == 0x030000
        && bar & !8 == BASE as u32
        && (0xb0c0..=0xb0c5).contains(&vbe)
        && w as usize == WIDTH
        && h as usize == HEIGHT
        && bpp == 32
        && enable & 3 == 1
        && stride == w
        && lines as usize >= HEIGHT * (PAGES + 1)
        && x == 0
        && y == 0
        && blocks == 256
        && FRAME * (PAGES + 1) <= blocks as usize * 65536
}

#[derive(Clone, Copy, Debug)]
pub struct Rect(pub usize, pub usize, pub usize, pub usize);

pub trait Device {
    // Normal users keep the lazy, one-page transfer policy.
    fn seed_on_boot(&mut self) -> bool { false }
    fn visible_y(&mut self) -> u16;
    fn copy(&mut self, page: usize, rect: Rect) -> usize;
    fn select_y(&mut self, y: u16);
}

pub struct Chain {
    // One bit per 20 by 16 tile. Each page retains its own unconsumed dirt.
    dirt: [[u64; ROWS]; PAGES],
    front: usize,
    uncertain: bool,
}

impl Chain {
    pub const fn new() -> Self {
        Self {
            dirt: [[u64::MAX; ROWS]; PAGES],
            front: 0,
            uncertain: false,
        }
    }

    fn mark(&mut self, Rect(x, y, w, h): Rect) -> Option<usize> {
        let right = x.checked_add(w)?;
        let bottom = y.checked_add(h)?;
        if w == 0 || h == 0 || right > WIDTH || bottom > HEIGHT {
            return None;
        }
        let mask = (u64::MAX << (x / TILE_W)) & (u64::MAX >> (63 - (right - 1) / TILE_W));
        for page in &mut self.dirt {
            for row in &mut page[y / TILE_H..=(bottom - 1) / TILE_H] {
                *row |= mask;
            }
        }
        Some(w * h)
    }

    /// Only a confirmed page switch consumes dirt. A failed partial copy
    /// leaves that page dirty. An unknown front page prohibits further writes.
    pub fn submit(
        &mut self,
        damage: impl Iterator<Item = Rect>,
        expected: usize,
        dev: &mut impl Device,
    ) -> Option<usize> {
        if self.uncertain {
            return None;
        }
        let mut total = 0usize;
        for rect in damage {
            total = total.checked_add(self.mark(rect)?)?;
        }
        if total == 0 || total != expected {
            return None;
        }
        if dev.visible_y() as usize != self.front * HEIGHT {
            self.uncertain = true;
            return None;
        }
        // Only the explicitly selected virtual servo display pays for
        // the two extra full copies, before the workers are started.
        // All pages use this submit's immutable backbuffer. No extra flip.
        let seed = self.front == 0 && dev.seed_on_boot();
        if seed {
            for hidden in 2..=PAGES {
                if dev.visible_y() != 0 {
                    self.uncertain = true;
                    return None;
                }
                if dev.copy(hidden, Rect(0, 0, WIDTH, HEIGHT)) != WIDTH * HEIGHT {
                    return None;
                }
            }
            if dev.visible_y() != 0 {
                self.uncertain = true;
                return None;
            }
        }
        let slot = self.front % PAGES;
        let page = slot + 1;
        let dirty = &self.dirt[slot];
        let mut row = 0;
        while row < ROWS {
            let mut bits = dirty[row];
            let start = row;
            row += 1;
            while row < ROWS && dirty[row] == bits {
                row += 1;
            }
            while bits != 0 {
                let col = bits.trailing_zeros() as usize;
                let count = (bits >> col).trailing_ones() as usize;
                let w = count * TILE_W;
                let h = (row - start) * TILE_H;
                let r = Rect(col * TILE_W, start * TILE_H, w, h);
                if dev.copy(page, r) != w * h {
                    return None;
                }
                bits &= !(u64::MAX >> (64 - count) << col);
            }
        }
        if seed && dev.visible_y() != 0 {
            self.uncertain = true;
            return None;
        }
        let y = (page * HEIGHT) as u16;
        dev.select_y(y);
        if dev.visible_y() != y {
            self.uncertain = true;
            return None;
        }
        if seed {
            self.dirt.fill([0; ROWS]);
        } else {
            self.dirt[slot].fill(0);
        }
        self.front = page;
        Some(page)
    }
}
