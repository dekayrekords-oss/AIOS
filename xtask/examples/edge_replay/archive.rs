//! Small, append-only capture segments on an exclusively owned AIOS filesystem.
//! The caller must be the only writer to this namespace. There is no O_EXCL in
//! the VFS API. Never use this with a second writer or an untrusted directory.
use crate::analysis::{fields, Replay, Report};
use crate::observer;
use crate::trace::Digest;
use aios_vfs::{FileSystem, FileType, Handle, OpenFlags, Path, VfsError};
use alloc::format;

pub const CAPACITY: u32 = 16;
pub const MAX_BYTES: usize = 1024 * 1024;
const HEADER: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Storage(VfsError),
    Invalid(&'static str),
    Close(VfsError),
    NoCapture,
    Full,
    BufferTooSmall,
    // A directory change may have happened. Reopen and inspect both names.
    PublicationUnknown(u32),
}

impl From<VfsError> for Error {
    fn from(err: VfsError) -> Self {
        Self::Storage(err)
    }
}

type Result<T> = core::result::Result<T, Error>;

pub struct Capture<T = Report> {
    pub slot: u32,
    pub len: usize,
    pub report: T,
}

pub struct Recovered {
    pub capture: Capture,
    pub staged: u32,
}

// The stores have different names and limits but use the same verified
// write, close, flush, readback, publication and recovery rules.
#[derive(Clone, Copy)]
enum Store {
    Text,
    Compact,
    Watch(observer::Cursor),
}

impl Store {
    fn limit(self) -> usize {
        match self {
            Self::Text => MAX_BYTES,
            Self::Compact => crate::compact::LIMIT,
            Self::Watch(_) => observer::LIMIT,
        }
    }

    fn check(self, bytes: &[u8]) -> Result<Verified> {
        match self {
            Self::Text => verify(bytes).map(Verified::Edge),
            Self::Compact => crate::compact::inspect(bytes).map(Verified::Edge).map_err(Error::Invalid),
            Self::Watch(_) => observer::inspect(bytes).map(Verified::Watch).map_err(Error::Invalid),
        }
    }
}

enum Verified {
    Edge(Report),
    Watch(observer::Summary),
}

impl Verified {
    fn checksum(&self) -> u64 {
        match self {
            Self::Edge(r) => r.checksum,
            Self::Watch(r) => r.checksum,
        }
    }
}

impl Capture<Verified> {
    fn edge(self) -> Result<Capture> {
        match self.report {
            Verified::Edge(report) => Ok(Capture { slot: self.slot, len: self.len, report }),
            _ => Err(Error::Invalid("wrong capture type")),
        }
    }
}

fn path(store: Store, slot: u32, staged: bool) -> Result<Path> {
    if slot >= CAPACITY {
        return Err(Error::Invalid("slot out of range"));
    }
    let ext = if staged { "TMP" } else { "LOG" };
    let prefix = match store {
        Store::Text => 'E',
        Store::Compact => 'P',
        Store::Watch(_) => 'W',
    };
    Ok(Path::parse(&format!("/{prefix}{slot:07}.{ext}"))?)
}

fn verify(bytes: &[u8]) -> Result<Report> {
    if bytes.is_empty() || bytes.len() > MAX_BYTES {
        return Err(Error::Invalid("capture size"));
    }
    let mut lines = bytes.split_inclusive(|&b| b == b'\n');
    let mut next = || lines.next().ok_or(Error::Invalid("missing line"));
    let head = fields(next()?, b"edge1 start ").map_err(Error::Invalid)?;
    let mut replay = Replay::start(head).map_err(Error::Invalid)?;
    for _ in 0..head[3] {
        let row = fields(next()?, b"edge1 tick ").map_err(Error::Invalid)?;
        replay.push(row).map_err(Error::Invalid)?;
    }
    let end = fields(next()?, b"edge1 end ").map_err(Error::Invalid)?;
    if lines.next().is_some() {
        return Err(Error::Invalid("trailing data"));
    }
    replay.finish(end).map_err(Error::Invalid)
}

fn envelope(slot: u32, size: usize, checksum: u64) -> [u8; HEADER] {
    let mut header = [0; HEADER];
    let slot = u64::from(slot);
    let size = size as u64;
    let binding = Digest::new().add(&[slot, size, checksum]);
    header[..8].copy_from_slice(b"AIOSCAP1");
    header[8..16].copy_from_slice(&slot.to_le_bytes());
    header[16..24].copy_from_slice(&size.to_le_bytes());
    header[24..].copy_from_slice(&binding.to_le_bytes());
    header
}

fn exists(fs: &mut dyn FileSystem, file: &Path) -> Result<bool> {
    match fs.stat(file) {
        Err(VfsError::NotFound) => Ok(false),
        Err(err) => Err(err.into()),
        Ok(s) if s.file_type == FileType::File => Ok(true),
        Ok(_) => Err(Error::Invalid("unexpected directory")),
    }
}

#[derive(Default)]
struct Index {
    next: u32,
    latest: Option<u32>,
    staged: u32,
}

fn scan(store: Store, fs: &mut dyn FileSystem) -> Result<Index> {
    let mut ix = Index::default();
    for slot in 0..CAPACITY {
        if exists(fs, &path(store, slot, true)?)? {
            ix.staged += 1;
            ix.next = slot + 1;
        }
        if exists(fs, &path(store, slot, false)?)? {
            ix.latest = Some(slot);
            ix.next = slot + 1;
        }
    }
    Ok(ix)
}

fn opened<T>(
    fs: &mut dyn FileSystem,
    p: &Path,
    flags: OpenFlags,
    action: impl FnOnce(&mut dyn FileSystem, Handle) -> Result<T>,
) -> Result<T> {
    let h = fs.open(p, flags)?;
    let result = action(fs, h);
    // The VFS consumes h even on a failed close. Do not retry it.
    fs.close(h).map_err(Error::Close)?;
    result
}

fn read_all(fs: &mut dyn FileSystem, h: Handle, mut dst: &mut [u8]) -> Result<()> {
    while !dst.is_empty() {
        let n = fs.read(h, dst)?;
        if n == 0 || n > dst.len() {
            return Err(Error::Invalid("short or invalid read"));
        }
        dst = &mut dst[n..];
    }
    Ok(())
}

fn write_all(fs: &mut dyn FileSystem, h: Handle, mut bytes: &[u8]) -> Result<()> {
    while !bytes.is_empty() {
        let n = fs.write(h, bytes)?;
        if n == 0 || n > bytes.len() {
            return Err(Error::Invalid("short or invalid write"));
        }
        bytes = &bytes[n..];
    }
    Ok(())
}

fn load(
    store: Store,
    fs: &mut dyn FileSystem,
    slot: u32,
    staged: bool,
    buf: &mut [u8],
) -> Result<Capture<Verified>> {
    let p = path(store, slot, staged)?;
    let stat = fs.stat(&p)?;
    if stat.file_type != FileType::File
        || stat.len <= HEADER as u64 || stat.len > (HEADER + store.limit()) as u64
    {
        return Err(Error::Invalid("stored size or type"));
    }
    let len = stat.len as usize - HEADER;
    let body = buf.get_mut(..len).ok_or(Error::BufferTooSmall)?;
    let mut header = [0u8; HEADER];
    opened(fs, &p, OpenFlags::READ, |fs, h| {
        read_all(fs, h, &mut header)?;
        read_all(fs, h, body)?;
        if fs.read(h, &mut [0u8; 1])? != 0 {
            return Err(Error::Invalid("unreported trailing data"));
        }
        Ok(())
    })?;
    let report = store.check(body)?;
    if header != envelope(slot, len, report.checksum()) {
        return Err(Error::Invalid("wrong slot, size or checksum"));
    }
    Ok(Capture { slot, len, report })
}

/// Scratch bytes are valid only on success and only up to the returned length.
pub fn read_slot(fs: &mut dyn FileSystem, slot: u32, buf: &mut [u8]) -> Result<Capture> {
    load(Store::Text, fs, slot, false, buf)?.edge()
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn read_compact_slot(
    fs: &mut dyn FileSystem, slot: u32, buf: &mut [u8],
) -> Result<Capture> {
    load(Store::Compact, fs, slot, false, buf)?.edge()
}

/// Never silently fall back from a damaged published file to an older one.
pub fn recover(fs: &mut dyn FileSystem, buf: &mut [u8]) -> Result<Recovered> {
    recover_from(Store::Text, fs, buf)
}

/// Return the most recent verified packed record in the independent P namespace.
pub fn recover_compact(fs: &mut dyn FileSystem, buf: &mut [u8]) -> Result<Recovered> {
    recover_from(Store::Compact, fs, buf)
}

fn recover_from(store: Store, fs: &mut dyn FileSystem, buf: &mut [u8]) -> Result<Recovered> {
    let ix = scan(store, fs)?;
    let capture = load(store, fs, ix.latest.ok_or(Error::NoCapture)?, false, buf)?.edge()?;
    Ok(Recovered { capture, staged: ix.staged })
}

/// Verify the original, its staged copy, then the published name. Nothing
/// overwrites existing captures. A failed stage consumes its slot if visible.
pub fn append(fs: &mut dyn FileSystem, bytes: &[u8], scratch: &mut [u8]) -> Result<u32> {
    append_to(Store::Text, fs, bytes, scratch)
}

/// Only complete, independently verified EDGEPK01 records qualify.
pub fn append_compact(
    fs: &mut dyn FileSystem,
    bytes: &[u8],
    scratch: &mut [u8],
) -> Result<u32> {
    append_to(Store::Compact, fs, bytes, scratch)
}

/// Observe a single bounded session per W namespace. Each committed segment
/// must continue the previous verified cursor, including the controller state.
pub fn append_observation(
    fs: &mut dyn FileSystem, bytes: &[u8], scratch: &mut [u8],
) -> Result<u32> {
    append_window(fs, bytes, scratch, observer::Cursor::START)
}

/// On a fresh volume the caller must supply the verified ending cursor of
/// the prior window. All subsequent segments use this volume's prior file.
pub fn append_window(
    fs: &mut dyn FileSystem, bytes: &[u8], scratch: &mut [u8], anchor: observer::Cursor,
) -> Result<u32> {
    if anchor.observed() % observer::WINDOW != 0 {
        return Err(Error::Invalid("unaligned observation window"));
    }
    append_to(Store::Watch(anchor), fs, bytes, scratch)
}

pub fn read_observation(
    fs: &mut dyn FileSystem, slot: u32, buf: &mut [u8], expected: observer::Cursor,
) -> Result<Capture<observer::Summary>> {
    let stored = load(Store::Watch(expected), fs, slot, false, buf)?;
    match stored.report {
        Verified::Watch(report) if report.start == expected => {
            Ok(Capture { slot, len: stored.len, report })
        }
        _ => Err(Error::Invalid("unexpected observation cursor")),
    }
}

fn append_to(
    store: Store,
    fs: &mut dyn FileSystem,
    bytes: &[u8],
    scratch: &mut [u8],
) -> Result<u32> {
    let report = store.check(bytes)?;
    if scratch.len() < bytes.len() {
        return Err(Error::BufferTooSmall);
    }
    let ix = scan(store, fs)?;
    if ix.next == CAPACITY {
        return Err(Error::Full);
    }
    let mut expected = match store {
        Store::Watch(anchor) => anchor,
        _ => observer::Cursor::START,
    };
    if let Some(latest) = ix.latest {
        let previous = load(store, fs, latest, false, scratch)?;
        if let Verified::Watch(summary) = previous.report {
            expected = summary.end;
        }
    }
    if let (Store::Watch(anchor), Verified::Watch(summary)) = (store, &report) {
        if summary.start.observed() / observer::WINDOW != anchor.observed() / observer::WINDOW {
            return Err(Error::Invalid("wrong observation window"));
        }
        if summary.start != expected {
            return Err(Error::Invalid("discontinuous observation segment"));
        }
    }
    let slot = ix.next;
    let stage = path(store, slot, true)?;
    let published = path(store, slot, false)?;
    let header = envelope(slot, bytes.len(), report.checksum());
    opened(fs, &stage, OpenFlags::CREATE, |fs, h| {
        write_all(fs, h, &header)?;
        write_all(fs, h, bytes)
    })?;
    fs.flush_cache()?;
    let staged = load(store, fs, slot, true, scratch)?;
    if &scratch[..staged.len] != bytes || exists(fs, &published)? {
        return Err(Error::Invalid("stage or destination changed"));
    }
    // Distinguish a failed stage from an uncertain publication. The VFS
    // can report an error after making the new name visible.
    let uncertain = |_| Error::PublicationUnknown(slot);
    fs.rename(&stage, &published).map_err(uncertain)?;
    fs.flush_cache().map_err(uncertain)?;
    let stored = load(store, fs, slot, false, scratch)
        .map_err(|_| Error::PublicationUnknown(slot))?;
    if &scratch[..stored.len] != bytes {
        return Err(Error::PublicationUnknown(slot));
    }
    Ok(slot)
}
