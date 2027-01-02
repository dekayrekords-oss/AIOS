//! MEOW OS v1 client surfaces. Host integration with the real software WM.
//!
//! The supervisor owns Server. A scheduled process receives only an Endpoint.
//! Every call and every input mutation is serialized by the exclusive borrow.
//! The byte arena stands for one validated, pinned user region. Never construct
//! it from unchecked registers. No physical mappings or syscall numbers here.
//! Pixels are leased exclusively. Damage is the publication boundary. A later
//! full repaint can only see published bytes. Snapshots are read-only copies.
//! The scheduler may park on a Ticket only after a final poll under its lock.

use super::wm::{
    self, Compositor, ComposeReport, PixelAllocator, Rect, ScreenInfo, WinId,
    WindowKind, WmError, MAX_DAMAGE_RECTS, MAX_WINDOWS, MAX_WINDOW_PIXELS,
};
use alloc::vec::Vec;
use aios_text_render::Surface;
use core::sync::atomic::{AtomicU32, Ordering};

pub const PAGE: usize = 4096;
pub const EVENTS: usize = 32;
pub const MAX_BYTES: usize = 24 * 1024 * 1024;
pub const WIRE: usize = 48;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Invalid, Stale, Denied, Exhausted, Unavailable,
}

type Result<T> = core::result::Result<T, Error>;

fn wm_error(e: WmError) -> Error {
    match e {
        WmError::InvalidRect | WmError::ScreenTooLarge => Error::Invalid,
        WmError::TooManyWindows | WmError::OutOfMemory => Error::Exhausted,
        _ => Error::Unavailable,
    }
}

// Never recycle an identity, even across two brokers in the same boot.
// The reserved high half of the low word is always zero.
fn fresh(slot: usize) -> Result<u64> {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    let epoch = NEXT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .map_err(|_| Error::Exhausted)?;
    Ok(((epoch as u64) << 32) | slot as u64)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Principal {
    slot: usize,
    key: u64,
}

struct Account {
    pid: u64,
    principal: Principal,
    limit: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Receipt {
    pub window: u64,
    pub area: Rect,
    pub pixels: u64,
    pub input: u64,
    pub pitch: u32,
}

impl Receipt {
    fn encode(self) -> [u8; WIRE] {
        let mut b = [0; WIRE];
        b[..8].copy_from_slice(&self.window.to_le_bytes());
        b[8..12].copy_from_slice(&self.area.x.to_le_bytes());
        b[12..16].copy_from_slice(&self.area.y.to_le_bytes());
        b[16..20].copy_from_slice(&self.area.w.to_le_bytes());
        b[20..24].copy_from_slice(&self.area.h.to_le_bytes());
        b[24..32].copy_from_slice(&self.pixels.to_le_bytes());
        b[32..40].copy_from_slice(&self.input.to_le_bytes());
        b[40..44].copy_from_slice(&self.pitch.to_le_bytes());
        b
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ticket {
    page: u64,
    serial: u64,
    expected: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wait {
    Changed, Armed(Ticket),
}

// Little-endian header: v1, header size, flags and count (u16 each),
// change sequence, oldest record id and total dropped (u64 each).
// Then 32 chronological eight-byte records. Empty and reserved bytes are zero.
// Acknowledgement is a separate checked operation. No user-written tail.
struct Inbox {
    data: [[u8; 8]; EVENTS],
    count: usize,
    first: u64,
    dropped: u64,
    focused: bool,
    closing: bool,
    epoch: u64,
    next_ticket: u64,
    wait: Option<Ticket>,
}

impl Inbox {
    fn new() -> Self {
        Self {
            data: [[0; 8]; EVENTS], count: 0, first: 1, dropped: 0,
            focused: false, closing: false, epoch: 1, next_ticket: 1, wait: None,
        }
    }

    fn changed(&mut self) {
        // At saturation all waits return Changed. There is no wrapping ABA.
        self.epoch = self.epoch.saturating_add(1);
    }

    fn push(&mut self, bytes: [u8; 8]) -> Result<()> {
        self.first.checked_add(self.count as u64 + 1).ok_or(Error::Exhausted)?;
        if self.count == EVENTS {
            self.data.copy_within(1..EVENTS, 0);
            self.first += 1;
            self.dropped += 1;
            self.count -= 1;
        }
        self.data[self.count] = bytes;
        self.count += 1;
        self.changed();
        Ok(())
    }

    fn page(&self, hidden: bool) -> [u8; PAGE] {
        let mut b = [0; PAGE];
        let flags = self.focused as u16 | ((self.closing as u16) << 1) | ((hidden as u16) << 2);
        b[..2].copy_from_slice(&1u16.to_le_bytes());
        b[2..4].copy_from_slice(&32u16.to_le_bytes());
        b[4..6].copy_from_slice(&flags.to_le_bytes());
        b[6..8].copy_from_slice(&(self.count as u16).to_le_bytes());
        b[8..16].copy_from_slice(&self.epoch.to_le_bytes());
        b[16..24].copy_from_slice(&self.first.to_le_bytes());
        b[24..32].copy_from_slice(&self.dropped.to_le_bytes());
        for (out, record) in b[32..].chunks_exact_mut(8).zip(&self.data[..self.count]) {
            out.copy_from_slice(record);
        }
        b
    }
}

fn words(len: usize, initial: u32) -> Result<Vec<u32>> {
    let mut words = Vec::new();
    words.try_reserve_exact(len).map_err(|_| Error::Exhausted)?;
    words.resize(len, initial);
    Ok(words)
}

struct Plane {
    area: Rect,
    stride: usize,
    charge: usize,
    staging: Vec<u32>,
    committed: Vec<u32>,
}

impl Plane {
    fn allocate(screen: ScreenInfo, frame: Rect, remaining: usize, bg_rgb: wm::Rgb) -> Result<Self> {
        // Reject before signed conversion or any WM geometry operation.
        if frame.x < 0 || frame.y < 0 || frame.w < wm::MIN_FRAME_W as u32
            || frame.h < (wm::TITLE_BAR_H + 2 * wm::BORDER + 1) as u32
            || frame.x as u64 + frame.w as u64 > screen.width as u64
            || frame.y as u64 + frame.h as u64 > screen.height as u64 {
            return Err(Error::Invalid);
        }
        let area = wm::client_rect(frame);
        let w = area.w as usize;
        let h = area.h as usize;
        let count = w.checked_mul(h).ok_or(Error::Invalid)?;
        if count > MAX_WINDOW_PIXELS { return Err(Error::Exhausted); }
        // Screen bounds above imply stride <= 1280 and height <= 800.
        let stride = (w + 15) & !15;
        let charge = (stride * h + 2 * count) * 4 + PAGE;
        if charge > remaining { return Err(Error::Exhausted); }
        let bg = bg_rgb.to_pixel(screen.format);
        Ok(Self { area, stride, charge, staging: words(stride * h, bg)?, committed: words(count, bg)? })
    }

    fn copy_overlap(&mut self, old: &Plane) {
        let width = self.area.w.min(old.area.w) as usize;
        for y in 0..self.area.h.min(old.area.h) as usize {
            let from = y * old.area.w as usize;
            let to = y * self.area.w as usize;
            let src = &old.committed[from..from + width];
            self.committed[to..to + width].copy_from_slice(src);
            self.staging[y*self.stride..y*self.stride + width].copy_from_slice(src);
        }
    }

    fn render(&self, target: &mut Surface<'_>, rect: Rect) {
        let w = self.area.w as usize;
        for y in rect.y as usize..rect.bottom() as usize {
            for x in rect.x as usize..rect.right() as usize {
                let drawn = target.set_pixel(x, y, self.committed[y*w+x]);
                debug_assert!(drawn);
            }
        }
    }

    fn attach(&self, wm: &mut Compositor, title: &str, frame: Rect) -> Result<WinId> {
        wm.create_window_initialized(title, frame, WindowKind::Frame, |s| {
            if s.width() != self.area.w as usize || s.height() != self.area.h as usize {
                return Err(WmError::InvalidRect);
            }
            self.render(s, Rect::new(0, 0, self.area.w, self.area.h));
            Ok(())
        }).map(|(id, ())| id).map_err(wm_error)
    }
}

struct Entry {
    owner: Principal,
    receipt: Receipt,
    frame: Rect,
    title: [u8; 64],
    len: usize,
    view: Option<WinId>,
    plane: Plane,
    inbox: Inbox,
}

impl Entry {
    fn name(&self) -> &str {
        core::str::from_utf8(&self.title[..self.len]).expect("validated title")
    }
}

/// Trusted supervisor object. Client calls take a short-lived Endpoint.
/// No endpoint or input/ticket contains a pointer into compositor memory.
pub struct Server {
    wm: Option<Compositor>,
    screen: ScreenInfo,
    client_bg: wm::Rgb,
    users: [Option<Account>; MAX_WINDOWS],
    windows: [Option<Entry>; MAX_WINDOWS],
    pending: usize,
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(wm) = self.wm.take() { wm.dispose(); }
    }
}

impl Server {
    pub fn new(screen: ScreenInfo, alloc: &'static dyn PixelAllocator) -> Result<Self> {
        let mut wm = Compositor::new_with(screen, alloc).map_err(wm_error)?;
        wm.set_cursor_visible(false);
        wm.set_wallpaper(wm::Wallpaper::Solid(wm::Rgb::BLACK));
        Ok(Self {
            wm: Some(wm), screen, client_bg: wm::Theme::DEFAULT.client_bg, pending: 0,
            users: core::array::from_fn(|_| None),
            windows: core::array::from_fn(|_| None),
        })
    }

    /// Supervisor-only appearance override for a hosted workspace shell.
    /// Leaves `Server::new`'s default black backdrop unchanged for other callers.
    pub fn set_appearance(&mut self, theme: wm::Theme, wallpaper: wm::Wallpaper) {
        self.client_bg = theme.client_bg;
        let wm = self.wm.as_mut().unwrap();
        wm.set_theme(theme);
        wm.set_wallpaper(wallpaper);
        wm.damage_all();
    }

    /// Only the supervisor may authenticate a PID and grant a desktop budget.
    pub fn grant(&mut self, pid: u64, desktop: bool, limit: usize) -> Result<Principal> {
        if !desktop { return Err(Error::Denied); }
        if pid == 0 || limit == 0 || limit > MAX_BYTES { return Err(Error::Invalid); }
        if self.users.iter().flatten().any(|a| a.pid == pid) { return Err(Error::Denied); }
        let slot = self.users.iter().position(Option::is_none).ok_or(Error::Exhausted)?;
        let principal = Principal { slot, key: fresh(slot)? };
        self.users[slot] = Some(Account { principal, pid, limit });
        Ok(principal)
    }

    fn account(&self, who: Principal) -> Result<&Account> {
        self.users.get(who.slot).and_then(Option::as_ref)
            .filter(|a| a.principal == who).ok_or(Error::Stale)
    }

    pub fn endpoint(&mut self, who: Principal) -> Result<Endpoint<'_>> {
        self.account(who)?;
        Ok(Endpoint { server: self, who })
    }

    pub fn used(&self, who: Principal) -> Result<usize> {
        self.account(who)?;
        Ok(self.windows.iter().flatten().filter(|e| e.owner == who).map(|e| e.plane.charge).sum())
    }

    fn available(&self, who: Principal) -> Result<usize> {
        let owner = self.account(who)?.limit - self.used(who)?;
        let all: usize = self.windows.iter().flatten().map(|e| e.plane.charge).sum();
        Ok(owner.min(MAX_BYTES - all))
    }

    fn sync_focus(&mut self) {
        let focus = self.wm.as_ref().unwrap().focused();
        for entry in self.windows.iter_mut().flatten() {
            let now = entry.view.is_some() && entry.view == focus;
            if entry.inbox.focused != now {
                entry.inbox.focused = now;
                entry.inbox.changed();
            }
        }
    }

    fn remove(&mut self, slot: usize) {
        // Unpublish before disposing the compositor reference. Mapping borrows
        // and present callbacks have necessarily ended before this &mut call.
        if let Some(mut e) = self.windows[slot].take() {
            e.inbox.wait = None;
            if let Some(v) = e.view {
                let removed = self.wm.as_mut().unwrap().destroy_window(v);
                debug_assert!(removed);
            }
        }
    }

    pub fn disconnect(&mut self, who: Principal) -> Result<usize> {
        self.account(who)?;
        self.users[who.slot] = None;
        let mut count = 0;
        for slot in 0..MAX_WINDOWS {
            if self.windows[slot].as_ref().is_some_and(|e| e.owner == who) {
                self.remove(slot);
                count += 1;
            }
        }
        self.sync_focus();
        Ok(count)
    }

    /// The supervisor sends decoded keys to the current focus only.
    pub fn key(&mut self, code: u16, down: bool, mods: u8) -> Result<()> {
        if code == 0 { return Err(Error::Invalid); }
        let [lo, hi] = code.to_le_bytes();
        let recipient = self.windows.iter_mut().flatten()
            .find(|e| e.inbox.focused).ok_or(Error::Unavailable)?;
        recipient.inbox.push([1, down as u8, mods, 0, lo, hi, 0, 0])
    }

    /// Client-local pointer sample. A stale focus or chrome hit never crosses
    /// into the newly focused window.
    pub fn pointer(&mut self, target: u64, x: u16, y: u16, buttons: u8) -> Result<()> {
        let e = self.windows.iter_mut().flatten()
            .find(|e| e.receipt.window == target && e.inbox.focused).ok_or(Error::Stale)?;
        if u32::from(x) >= e.receipt.area.w || u32::from(y) >= e.receipt.area.h || buttons > 7 {
            return Err(Error::Invalid);
        }
        let [a, b] = x.to_le_bytes();
        let [c, d] = y.to_le_bytes();
        e.inbox.push([2, buttons, 0, 0, a, b, c, d])
    }

    pub fn request_close(&mut self, window: u64) -> Result<()> {
        let e = self.windows.iter_mut().flatten()
            .find(|e| e.receipt.window == window).ok_or(Error::Stale)?;
        if !e.inbox.closing {
            e.inbox.closing = true;
            e.inbox.changed();
        }
        Ok(())
    }

    pub fn present(&mut self, send: impl FnOnce(&ComposeReport, &[u32], ScreenInfo) -> usize) -> usize {
        self.pending = 0;
        self.wm.as_mut().unwrap().compose_and_present(send)
    }
}

/// A writable client lease. Dropping or releasing it only ends access.
/// Neither action publishes the staging buffer. The lifetime prevents
/// use of a retained slice after release or across process death.
pub struct Pixels<'a> {
    words: &'a mut [u32],
    pub area: Rect,
    pub pitch: u32,
}

impl Pixels<'_> {
    pub fn words(&mut self) -> &mut [u32] { self.words }
    pub fn release(self) {}
}

pub struct Endpoint<'a> {
    server: &'a mut Server,
    who: Principal,
}

fn word<const N: usize>(bytes: &[u8], offset: usize) -> [u8; N] {
    bytes[offset..offset+N].try_into().unwrap()
}

fn range(base: u64, size: usize, ptr: u64, len: usize) -> Result<core::ops::Range<usize>> {
    let limit = base.checked_add(size as u64).ok_or(Error::Invalid)?;
    let end = ptr.checked_add(len as u64).ok_or(Error::Invalid)?;
    if base < 0x1_0000 || limit > 0x0000_8000_0000_0000 || ptr < base || end > limit || len == 0 {
        return Err(Error::Invalid);
    }
    Ok((ptr - base) as usize..(end - base) as usize)
}

impl Endpoint<'_> {
    fn index(&self, handle: u64, select: impl FnOnce(Receipt) -> u64) -> Result<usize> {
        if handle >> 32 == 0 || handle & 0xffff_0000 != 0 { return Err(Error::Invalid); }
        let i = (handle & 0xffff) as usize;
        let entry = self.server.windows.get(i).and_then(Option::as_ref).ok_or(Error::Stale)?;
        if entry.owner != self.who { return Err(Error::Denied); }
        if select(entry.receipt) != handle { return Err(Error::Stale); }
        Ok(i)
    }

    /// v1 request, immutable title and 48-byte result must be three disjoint
    /// ranges of the same validated memory grant. Reserved fields must be zero.
    pub fn create(&mut self, memory: &mut [u8], base: u64, address: u64, len: u64) -> Result<Receipt> {
        if len != WIRE as u64 || address & 7 != 0 { return Err(Error::Invalid); }
        let src = range(base, memory.len(), address, WIRE)?;
        let q = &memory[src.clone()];
        if u16::from_le_bytes(word(q, 0)) != 1 || u16::from_le_bytes(word(q, 2)) != WIRE as u16
            || u32::from_le_bytes(word(q, 4)) != 0 || u32::from_le_bytes(word(q, 36)) != 0 {
            return Err(Error::Invalid);
        }
        let frame = Rect::new(
            i32::from_le_bytes(word(q, 8)), i32::from_le_bytes(word(q, 12)),
            u32::from_le_bytes(word(q, 16)), u32::from_le_bytes(word(q, 20)),
        );
        let size = u32::from_le_bytes(word(q, 32)) as usize;
        let dest = u64::from_le_bytes(word(q, 40));
        if size > 64 || dest & 7 != 0 { return Err(Error::Invalid); }
        let title = range(base, memory.len(), u64::from_le_bytes(word(q, 24)), size)?;
        let out = range(base, memory.len(), dest, WIRE)?;
        for (a, b) in [(&src, &title), (&src, &out), (&title, &out)] {
            if a.start < b.end && b.start < a.end { return Err(Error::Invalid); }
        }
        let name = core::str::from_utf8(&memory[title]).map_err(|_| Error::Invalid)?;
        if name.as_bytes().contains(&0) { return Err(Error::Invalid); }
        let s = &mut *self.server;
        let slot = s.windows.iter().position(Option::is_none).ok_or(Error::Exhausted)?;
        let plane = Plane::allocate(s.screen, frame, s.available(self.who)?, s.client_bg)?;
        let receipt = Receipt {
            window: fresh(slot)?, area: plane.area, pixels: fresh(slot)?, input: fresh(slot)?,
            pitch: (plane.stride * 4) as u32,
        };
        let mut saved = [0; 64];
        saved[..size].copy_from_slice(name.as_bytes());
        let view = plane.attach(s.wm.as_mut().unwrap(), name, frame)?;
        s.windows[slot] = Some(Entry {
            owner: self.who, receipt, frame, title: saved, len: size, view: Some(view),
            plane, inbox: Inbox::new(),
        });
        s.sync_focus();
        memory[out].copy_from_slice(&receipt.encode());
        Ok(receipt)
    }

    pub fn map(&mut self, pixels: u64, pitch: u64, bytes: u64) -> Result<Pixels<'_>> {
        let i = self.index(pixels, |r| r.pixels)?;
        let e = self.server.windows[i].as_mut().unwrap();
        if pitch != u64::from(e.receipt.pitch) || bytes != (e.plane.staging.len() as u64) * 4 {
            return Err(Error::Invalid);
        }
        Ok(Pixels { area: e.plane.area, pitch: e.receipt.pitch, words: &mut e.plane.staging })
    }

    pub fn damage(&mut self, window: u64, registers: [u64; 4]) -> Result<Rect> {
        let i = self.index(window, |r| r.window)?;
        if registers.iter().any(|n| *n > u32::MAX as u64) { return Err(Error::Invalid); }
        let [x, y, w, h] = registers;
        let (x, y) = (x as u32 as i32 as i64, y as u32 as i32 as i64);
        let s = &mut *self.server;
        let e = s.windows[i].as_mut().unwrap();
        let plane = &mut e.plane;
        let right = (x + w as i64).min(plane.area.w as i64);
        let bottom = (y + h as i64).min(plane.area.h as i64);
        let (x, y) = (x.max(0), y.max(0));
        if x >= right || y >= bottom { return Err(Error::Invalid); }
        let clip = Rect::new(x as i32, y as i32, (right-x) as u32, (bottom-y) as u32);
        for row in y as usize..bottom as usize {
            let from = row * plane.stride + x as usize;
            let to = row * plane.area.w as usize + x as usize;
            let n = clip.w as usize;
            plane.committed[to..to+n].copy_from_slice(&plane.staging[from..from+n]);
        }
        if let Some(view) = e.view {
            let wm = s.wm.as_mut().unwrap();
            wm.with_window_surface(view, |target| plane.render(target, clip)).expect("owned surface");
            if s.pending >= MAX_DAMAGE_RECTS {
                wm.damage_all();
            } else {
                let marked = wm.damage_window_rect(view, clip);
                debug_assert!(marked);
                s.pending += 1;
            }
        }
        Ok(clip)
    }

    pub fn activate(&mut self, window: u64) -> Result<()> {
        let i = self.index(window, |r| r.window)?;
        let s = &mut *self.server;
        let view = s.windows[i].as_ref().unwrap().view.ok_or(Error::Unavailable)?;
        if !s.wm.as_mut().unwrap().focus(view) { return Err(Error::Stale); }
        s.sync_focus();
        Ok(())
    }

    /// Resize and re-activate. Reserve both generations until the compositor
    /// has accepted the replacement. A full allocator or WM leaves the old
    /// receipt, focus, pixels, and input intact. Discard unpublished staging.
    pub fn resize(&mut self, window: u64, frame: Rect) -> Result<Receipt> {
        let i = self.index(window, |r| r.window)?;
        let s = &mut *self.server;
        let mut next = Plane::allocate(s.screen, frame, s.available(self.who)?, s.client_bg)?;
        let e = s.windows[i].as_mut().unwrap();
        let old = e.view.ok_or(Error::Unavailable)?;
        let pixels = fresh(i)?;
        next.copy_overlap(&e.plane);
        let wm = s.wm.as_mut().unwrap();
        let new = next.attach(wm, e.name(), frame)?;
        let removed = wm.destroy_window(old);
        debug_assert!(removed);
        e.view = Some(new);
        e.frame = frame;
        e.receipt.area = next.area;
        e.receipt.pitch = (next.stride * 4) as u32;
        e.receipt.pixels = pixels;
        e.plane = next;
        e.inbox.changed();
        let receipt = e.receipt;
        s.sync_focus();
        Ok(receipt)
    }

    pub fn hide(&mut self, window: u64) -> Result<()> {
        let i = self.index(window, |r| r.window)?;
        let s = &mut *self.server;
        let e = s.windows[i].as_mut().unwrap();
        if let Some(view) = e.view.take() {
            let removed = s.wm.as_mut().unwrap().destroy_window(view);
            debug_assert!(removed);
            e.inbox.changed();
            s.sync_focus();
        }
        Ok(())
    }

    pub fn restore(&mut self, window: u64) -> Result<()> {
        let i = self.index(window, |r| r.window)?;
        let s = &mut *self.server;
        let e = s.windows[i].as_mut().unwrap();
        if e.view.is_none() {
            let id = e.plane.attach(s.wm.as_mut().unwrap(), e.name(), e.frame)?;
            e.view = Some(id);
            e.inbox.changed();
            s.sync_focus();
        }
        Ok(())
    }

    pub fn destroy(&mut self, window: u64) -> Result<()> {
        let i = self.index(window, |r| r.window)?;
        self.server.remove(i);
        self.server.sync_focus();
        Ok(())
    }

    fn entry(&mut self, input: u64) -> Result<&mut Entry> {
        let i = self.index(input, |r| r.input)?;
        Ok(self.server.windows[i].as_mut().unwrap())
    }

    pub fn snapshot(&mut self, input: u64) -> Result<[u8; PAGE]> {
        let e = self.entry(input)?;
        Ok(e.inbox.page(e.view.is_none()))
    }

    /// Accept a close prompt for this endpoint. Buttons/keys that arrived
    /// before the prompt was visible cannot authorize loss of edits.
    pub fn confirmation_barrier(&mut self, input:u64) -> Result<()> {
        let q=&mut self.entry(input)?.inbox;
        q.first=q.first.checked_add(q.count as u64).ok_or(Error::Exhausted)?;
        q.data.fill([0;8]);
        q.count=0;
        q.closing=false;
        q.changed();
        Ok(())
    }

    pub fn acknowledge(&mut self, input: u64, first: u64, count: usize) -> Result<()> {
        let q = &mut self.entry(input)?.inbox;
        if first != q.first { return Err(Error::Stale); }
        if count == 0 || count > q.count { return Err(Error::Invalid); }
        q.data.copy_within(count..q.count, 0);
        q.first += count as u64;
        q.count -= count;
        q.changed();
        Ok(())
    }

    /// The observation, recheck and arm are serialized with producer changes.
    /// Pending input or close is level-triggered, even at the same sequence.
    pub fn arm(&mut self, input: u64, observed: u64) -> Result<Wait> {
        let q = &mut self.entry(input)?.inbox;
        if q.wait.is_some() { return Err(Error::Unavailable); }
        if q.epoch != observed || q.count != 0 || q.closing || q.epoch == u64::MAX {
            return Ok(Wait::Changed);
        }
        let serial = q.next_ticket;
        q.next_ticket = serial.checked_add(1).ok_or(Error::Exhausted)?;
        let ticket = Ticket { page: input, serial, expected: observed };
        q.wait = Some(ticket);
        Ok(Wait::Armed(ticket))
    }

    pub fn poll(&mut self, ticket: Ticket) -> Result<bool> {
        let q = &mut self.entry(ticket.page)?.inbox;
        if q.wait != Some(ticket) { return Err(Error::Stale); }
        if q.epoch == ticket.expected { return Ok(false); }
        q.wait = None;
        Ok(true)
    }

    pub fn cancel(&mut self, ticket: Ticket) -> Result<()> {
        let q = &mut self.entry(ticket.page)?.inbox;
        if q.wait != Some(ticket) { return Err(Error::Stale); }
        q.wait = None;
        Ok(())
    }
}
