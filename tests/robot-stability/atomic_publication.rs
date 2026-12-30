//! In-memory publication protocol for one already-selected name.
//! No driver dispatch or physical device adapter. Volatile cache state is
//! intentionally separate from the MemoryBlock examined on restart.
#![cfg_attr(not(test),no_std)]
extern crate alloc;
use alloc::vec::Vec;
use aios_storage_block::{BlockDevice, MemoryBlock, SyncBehaviour, SyncError};
use core::sync::atomic::{AtomicU64, Ordering};

const SECTOR: usize = 512;
const PAGES: usize = 8;
pub const MAX: usize = PAGES * SECTOR;
const NEIGHBOR: usize = 2 + 2 * PAGES;
type Page = [u8; SECTOR];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Mount, Examine(usize), EndRecovery, Preflight, RetireOldHeader, FlushHeader,
    Copy(usize), Write(usize), RetireDescriptor, FlushData, VerifyData,
    Recheck, Publish, FlushNamespace, VerifyNamespace, Reply,
}

#[derive(Clone, Copy, Debug)]
pub enum Loss {
    Before,
    After,
    // A device may persist some bytes even when the caller got no reply.
    Prefix(usize),
    // Or it may destage an arbitrary subset of dirty sectors out of order.
    Subset(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    NotMounted, Stale, Full, Unsupported, Unconfirmed, Corrupt, Cancelled,
    NoProgress, TooMuch, Exhausted, Interrupted, Unknown,
}
type Result<T> = core::result::Result<T, Failure>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Document {
    pub generation: u64,
    pub tx: u64,
    pub data: Option<Vec<u8>>,
    slot: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Token {
    namespace: u64,
    generation: u64,
    present: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub limit: usize,
    pub cancel_before_publish: bool,
    pub corrupt_cache: bool,
    pub space: usize,
    pub excess_write: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self { limit: SECTOR, cancel_before_publish: false, corrupt_cache: false,
               space: MAX, excess_write: false }
    }
}

// Media error detection for the memory model only. This is not an
// authentication tag. Confirmed publication also compares every byte.
fn crc(data: &[u8]) -> u32 {
    let mut c = u32::MAX;
    for byte in data {
        c ^= *byte as u32;
        for _ in 0..8 {
            c = (c >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(c & 1));
        }
    }
    !c
}

fn page(slot: usize, i: usize) -> usize {
    assert!(slot < 2 && i < PAGES);
    2 + slot * PAGES + i
}

fn header(doc: &Document) -> Page {
    let mut out = [0; SECTOR];
    let data = doc.data.as_deref().unwrap_or_default();
    out[..8].copy_from_slice(b"MEOFILE1");
    out[8..16].copy_from_slice(&doc.generation.to_le_bytes());
    out[16..24].copy_from_slice(&doc.tx.to_le_bytes());
    out[24..28].copy_from_slice(&(data.len() as u32).to_le_bytes());
    out[28..32].copy_from_slice(&crc(data).to_le_bytes());
    out[32] = u8::from(doc.data.is_some());
    out[33] = doc.slot as u8;
    let check = crc(&out[..34]);
    out[34..38].copy_from_slice(&check.to_le_bytes());
    // The inactive sector is invalidated and flushed before being reused.
    // Require its last byte too so a prefix write is never a commit.
    out[SECTOR - 1] = 0xa9;
    out
}

pub struct Disk {
    media: MemoryBlock,
    dirty: [Option<Page>; NEIGHBOR],
    pub history: Vec<Step>,
    cut: Option<(usize, Loss)>,
    current: Option<Document>,
    namespace: u64,
    live: bool,
    publishing: bool,
}

impl Disk {
    pub fn format(data: Option<&[u8]>) -> Self {
        assert!(data.map_or(0, <[u8]>::len) <= MAX);
        let mut media = MemoryBlock::sized((NEIGHBOR + 1) as u64, SECTOR as u32);
        let old = Document { generation: 1, tx: 0, data: data.map(<[u8]>::to_vec), slot: 0 };
        if let Some(bytes) = &old.data {
            for (i, chunk) in bytes.chunks(SECTOR).enumerate() {
                let mut sector = [0; SECTOR];
                sector[..chunk.len()].copy_from_slice(chunk);
                media.write_sector(page(0, i) as u64, &sector).unwrap();
            }
        }
        media.write_sector(0, &header(&old)).unwrap();
        media.write_sector(NEIGHBOR as u64, &[0x63; SECTOR]).unwrap();
        media.flush().unwrap();
        Self::from_stable(media.bytes())
    }

    /// Simulate a cold mount using only bytes that reached the lower layer.
    pub fn from_stable(image: &[u8]) -> Self {
        assert_eq!(image.len(), (NEIGHBOR + 1) * SECTOR);
        Self {
            media: MemoryBlock::new(image.to_vec(), SECTOR as u32), dirty: [None; NEIGHBOR],
            history: Vec::new(), cut: None, current: None, namespace: 0, live: false, publishing: false,
        }
    }

    pub fn stable(&self) -> &[u8] { self.media.bytes() }
    pub fn neighbor(&self) -> &[u8] { &self.stable()[NEIGHBOR * SECTOR..] }
    pub fn set_sync(&mut self, mode: SyncBehaviour) { self.media.set_sync(mode); }

    #[cfg(volatile_turn)]
    pub fn can_trim_trace(&self) -> bool {
        // live means a staging descriptor is in use, not a mounted volume.
        self.retired() && self.namespace!=0 && self.current.is_some() &&
            self.cut.is_none() && !self.publishing && self.dirty.iter().all(Option::is_none)
    }

    pub fn arm(&mut self, at: usize, fail: Loss) {
        self.history.clear();
        self.cut = Some((at, fail));
    }

    fn record(&mut self, op: Step) -> Option<Loss> {
        let index = self.history.len();
        self.history.push(op);
        self.cut.and_then(|(n, loss)| (index == n).then_some(loss))
    }

    fn fail(&mut self) -> Failure {
        self.live = false;
        self.current = None;
        self.dirty.fill(None);
        self.namespace = 0;
        if self.publishing { Failure::Unknown } else { Failure::Interrupted }
    }

    fn observe(&mut self, op: Step) -> Result<()> {
        if self.record(op).is_some() { return Err(self.fail()); }
        Ok(())
    }

    fn sector(&self, sector: usize) -> &[u8] {
        &self.stable()[sector * SECTOR..(sector + 1) * SECTOR]
    }

    fn put(&mut self, op: Step, sector: usize, data: Page) -> Result<()> {
        assert!(sector < NEIGHBOR);
        match self.record(op) {
            None => { self.dirty[sector] = Some(data); Ok(()) }
            Some(Loss::Before) => Err(self.fail()),
            Some(Loss::Prefix(len)) => {
                let n = len.min(SECTOR);
                self.media.bytes_mut()[sector * SECTOR..sector * SECTOR+n].copy_from_slice(&data[..n]);
                Err(self.fail())
            }
            Some(Loss::After) => {
                self.media.write_sector(sector as u64, &data).unwrap();
                Err(self.fail())
            }
            Some(Loss::Subset(mask)) => {
                self.dirty[sector] = Some(data);
                self.persist(mask);
                Err(self.fail())
            }
        }
    }

    fn persist(&mut self, mask: u32) {
        for (i, pending) in self.dirty.iter_mut().enumerate().rev() {
            if mask & (1 << i) != 0 {
                if let Some(bytes) = pending.take() {
                    self.media.write_sector(i as u64, &bytes).unwrap();
                }
            }
        }
    }

    fn flush(&mut self, op: Step) -> Result<()> {
        match self.record(op) {
            Some(Loss::Before) => return Err(self.fail()),
            Some(Loss::Subset(mask)) => { self.persist(mask); return Err(self.fail()); }
            Some(Loss::Prefix(len)) => {
                // Partial completion of the cache barrier, measured in sectors.
                let mut todo = len;
                for i in 0..NEIGHBOR {
                    if todo == 0 { break; }
                    if self.dirty[i].is_some() {
                        self.persist(1 << i);
                        todo -= 1;
                    }
                }
                return Err(self.fail());
            }
            Some(Loss::After) => {
                self.persist(u32::MAX);
                return Err(self.fail());
            }
            None => {}
        }
        self.persist(u32::MAX);
        if self.media.flush().is_err() {
            let _ = self.fail();
            return Err(if self.publishing { Failure::Unknown } else { Failure::Unconfirmed });
        }
        Ok(())
    }

    fn payload(&self, slot: usize, length: usize) -> &[u8] {
        let offset = page(slot, 0) * SECTOR;
        &self.stable()[offset..offset + length]
    }

    fn candidate(&self, slot: usize) -> Option<Document> {
        let raw = self.sector(slot);
        let n = u32::from_le_bytes(raw[24..28].try_into().ok()?) as usize;
        if n > MAX || raw[32] > 1 || (raw[32] == 0 && n != 0) { return None; }
        let doc = Document {
            generation: u64::from_le_bytes(raw[8..16].try_into().ok()?),
            tx: u64::from_le_bytes(raw[16..24].try_into().ok()?),
            data: (raw[32] != 0).then(|| self.payload(slot, n).to_vec()), slot,
        };
        if doc.generation == 0 || raw != &header(&doc)[..] { return None; }
        Some(doc)
    }

    pub fn recover(&mut self) -> Result<Document> {
        static NAMESPACE: AtomicU64 = AtomicU64::new(1);
        self.current = None;
        self.namespace = 0;
        self.live = false;
        self.dirty.fill(None);
        self.publishing = false;
        self.observe(Step::Mount)?;
        self.observe(Step::Examine(0))?;
        let a = self.candidate(0);
        self.observe(Step::Examine(1))?;
        let b = self.candidate(1);
        let picked = match (a, b) {
            (Some(a), Some(b)) => {
                let (old, new) = if a.generation < b.generation { (a, b) } else { (b, a) };
                if old.generation.checked_add(1) != Some(new.generation) || old.tx >= new.tx {
                    return Err(Failure::Corrupt);
                }
                new
            }
            (Some(x), None) | (None, Some(x)) => x,
            (None, None) => return Err(Failure::Corrupt),
        };
        self.observe(Step::EndRecovery)?;
        self.namespace = NAMESPACE.fetch_update(Ordering::Relaxed, Ordering::Relaxed,
            |v| v.checked_add(1)).map_err(|_| Failure::Exhausted)?;
        self.current = Some(picked.clone());
        Ok(picked)
    }

    pub fn token(&self) -> Result<Token> {
        let record = self.current.as_ref().ok_or(Failure::NotMounted)?;
        Ok(Token { namespace: self.namespace, generation: record.generation, present: record.data.is_some() })
    }

    pub fn reconcile(&self, tx: u64, bytes: &[u8]) -> Result<bool> {
        let doc = self.current.as_ref().ok_or(Failure::NotMounted)?;
        if tx == 0 || doc.tx > tx { return Err(Failure::Stale); }
        if doc.tx < tx { return Ok(false); }
        if doc.data.as_deref() != Some(bytes) { return Err(Failure::Stale); }
        Ok(true)
    }

    pub fn retired(&self) -> bool { !self.live }

    pub fn commit(&mut self, expected: Token, tx: u64, data: &[u8], opt: Options) -> Result<Document> {
        self.publishing = false;
        if expected != self.token()? { return Err(Failure::Stale); }
        let old = self.current.clone().ok_or(Failure::NotMounted)?;
        if tx <= old.tx { return Err(Failure::Stale); }
        if data.len() > MAX || data.len() > opt.space { return Err(Failure::Full); }
        let generation = old.generation.checked_add(1).ok_or(Failure::Exhausted)?;
        self.observe(Step::Preflight)?;
        self.media.flush().map_err(|e| match e {
            SyncError::Unsupported => Failure::Unsupported,
            _ => Failure::Unconfirmed,
        })?;
        let next = 1 - old.slot;
        let doc = Document { generation, tx, data: Some(data.to_vec()), slot: next };
        self.put(Step::RetireOldHeader, next, [0; SECTOR])?;
        self.flush(Step::FlushHeader)?;
        let frozen = doc.data.as_deref().unwrap();
        self.live = true;
        let result = (|| {
            let mut pos = 0;
            while pos < frozen.len() {
                self.observe(Step::Copy(pos))?;
                let end = (frozen.len() - pos).min(SECTOR - pos % SECTOR);
                let accepted = if opt.excess_write { end + 1 } else { opt.limit.min(end) };
                if accepted == 0 { return Err(Failure::NoProgress); }
                if accepted > end { return Err(Failure::TooMuch); }
                let index = page(next, pos / SECTOR);
                let mut block = self.dirty[index].unwrap_or([0; SECTOR]);
                let start = pos % SECTOR;
                block[start..start + accepted].copy_from_slice(&frozen[pos..pos + accepted]);
                self.put(Step::Write(pos), index, block)?;
                pos += accepted;
            }
            self.observe(Step::RetireDescriptor)
        })();
        self.live = false;
        if let Err(e) = result { self.dirty.fill(None); return Err(e); }
        if opt.corrupt_cache && !frozen.is_empty() {
            self.dirty[page(next, 0)].as_mut().unwrap()[0] ^= 0x40;
        }
        self.flush(Step::FlushData)?;
        self.observe(Step::VerifyData)?;
        if self.payload(next, frozen.len()) != frozen { return Err(Failure::Corrupt); }
        self.observe(Step::Recheck)?;
        if opt.cancel_before_publish { return Err(Failure::Cancelled); }
        if expected != self.token()? || self.candidate(old.slot) != Some(old) {
            return Err(Failure::Stale);
        }
        self.publishing = true;
        self.put(Step::Publish, next, header(&doc))?;
        self.flush(Step::FlushNamespace)?;
        self.observe(Step::VerifyNamespace)?;
        if self.candidate(next) != Some(doc.clone()) { return Err(self.fail()); }
        self.current = Some(doc.clone());
        self.observe(Step::Reply)?;
        self.publishing = false;
        Ok(doc)
    }
}

#[test]
fn revision_and_transaction_wrap_fail_closed_without_a_write() {
    let mut d = Disk::format(Some(b"old"));
    d.recover().unwrap();
    d.current.as_mut().unwrap().generation = u64::MAX;
    let old = d.stable().to_vec();
    assert_eq!(d.commit(d.token().unwrap(), 1, b"new", Options::default()), Err(Failure::Exhausted));
    assert_eq!(old, d.stable());
    d.recover().unwrap();
    d.commit(d.token().unwrap(), u64::MAX, b"new", Options::default()).unwrap();
    for tx in [0, 1, u64::MAX] {
        assert_eq!(d.commit(d.token().unwrap(), tx, b"retry", Options::default()), Err(Failure::Stale));
    }
}

#[test]
fn ambiguous_or_inconsistent_roots_cannot_be_mounted() {
    for (generation, tx) in [(1, 1), (3, 2), (2, 0)] {
        let mut d = Disk::format(None);
        let other = Document { generation, tx, data: Some(vec![]), slot: 1 };
        d.media.write_sector(1, &header(&other)).unwrap();
        assert_eq!(d.recover(), Err(Failure::Corrupt));
        assert!(d.token().is_err());
    }
    let mut d = Disk::format(Some(b"essential"));
    d.media.bytes_mut()[page(0, 0) * SECTOR] ^= 0x80;
    assert_eq!(d.recover(), Err(Failure::Corrupt));
}

#[test]
fn alternating_slots_are_disjoint_even_when_writing_the_maximum() {
    let mut d = Disk::format(None);
    d.recover().unwrap();
    let mut last = None;
    for tx in 1..=35 {
        let old = d.current.as_ref().unwrap().clone();
        let bytes = vec![tx as u8; if tx % 3 == 0 { 1 } else { MAX }];
        let doc = d.commit(d.token().unwrap(), tx, &bytes, Options::default()).unwrap();
        assert_ne!(doc.slot, old.slot);
        assert_eq!(d.candidate(old.slot).unwrap().data, last);
        for i in 0..PAGES {
            assert_ne!(page(old.slot, i), page(doc.slot, i));
            assert!(page(doc.slot, i) < NEIGHBOR);
        }
        assert_eq!(d.recover().unwrap(), doc);
        assert_eq!(doc.data.as_deref(), Some(bytes.as_slice()));
        last = Some(bytes);
        assert_eq!(d.neighbor(), &[0x63; SECTOR]);
    }
}
