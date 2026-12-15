use super::archive::{self, Error, CAPACITY, MAX_BYTES};
use super::host::Volume;
use super::timing::{Totals, PERIOD_NS};
use super::trace::{Export, STALE, VETO};
use aios_exfat::ExFatFilesystem;
use aios_vfs::{DirEntry, FileSystem, Handle, OpenFlags, Path, SeekFrom, Stat, VfsError};

type V<T> = Result<T, VfsError>;

fn capture(n: u64) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut writer = Export::begin(|line: &[u8]| {
        bytes.extend_from_slice(line);
        true
    }, 0, PERIOD_NS, n).unwrap();
    for i in 0..n {
        let due = (i + 1) * PERIOD_NS;
        let flags = match i { 2 => VETO, 3 => STALE, _ => 0 };
        writer.tick(due, due + 13, due + 777, 0, flags).unwrap();
    }
    writer.finish(Totals::default()).unwrap();
    bytes
}

fn path(s: &str) -> Path {
    Path::parse(s).unwrap()
}

fn write_file(fs: &mut dyn FileSystem, p: &str, data: &[u8]) {
    let h = fs.open(&path(p), OpenFlags::TRUNCATE).unwrap();
    assert_eq!(fs.write(h, data).unwrap(), data.len());
    fs.close(h).unwrap();
}

#[test]
fn archive_reopens_actual_exfat_sectors_and_recent_rows() {
    let disk = Volume::empty();
    let mut buf = vec![0; MAX_BYTES];
    let short = capture(16);
    let long = capture(10_000);
    {
        let mut fs = disk.open().unwrap();
        assert_eq!(archive::append(&mut fs, &short, &mut buf), Ok(0));
        assert_eq!(archive::append(&mut fs, &long, &mut buf), Ok(1));
    }
    let restored = disk.reopen().unwrap();
    let mut fs = restored.open().unwrap();
    buf.fill(0);
    let result = archive::recover(&mut fs, &mut buf).unwrap();
    let r = result.capture;
    assert_eq!((r.slot, result.staged), (1, 0));
    assert_eq!(&buf[..r.len], long.as_slice());
    assert_eq!(r.report.slots(), 10_000);
    assert_eq!(r.report.recent().next().unwrap().id, 9984);
    assert_eq!(r.report.recent().last().unwrap().id, 9999);
    let event = r.report.last_incident.unwrap();
    assert_eq!(event.before.unwrap().flags, VETO);
    assert_eq!(event.first.flags, STALE);
    assert_eq!(event.recovered.unwrap().id, 4);
    let old = archive::read_slot(&mut fs, 0, &mut buf).unwrap();
    assert_eq!(&buf[..old.len], short.as_slice());
}

#[test]
fn archive_preserves_interrupted_stage_and_never_reuses_it() {
    let disk = Volume::empty();
    let mut buf = [0; 4096];
    {
        let mut fs = disk.open().unwrap();
        archive::append(&mut fs, &capture(1), &mut buf).unwrap();
        write_file(&mut fs, "/E0000001.TMP", b"partial");
    }
    let mut fs = disk.reopen().unwrap().open().unwrap();
    let prior = archive::recover(&mut fs, &mut buf).unwrap();
    assert_eq!((prior.capture.slot, prior.staged), (0, 1));
    assert_eq!(archive::append(&mut fs, &capture(2), &mut buf), Ok(2));
    assert_eq!(fs.stat(&path("/E0000001.TMP")).unwrap().len, 7);
    let newest = archive::recover(&mut fs, &mut buf).unwrap();
    assert_eq!((newest.capture.slot, newest.staged), (2, 1));
    assert_eq!(newest.capture.report.count, 2);
}

#[test]
fn archive_rejects_damaged_or_misplaced_published_data() {
    let disk = Volume::empty();
    let mut fs = disk.open().unwrap();
    let mut buf = [0; 4096];
    archive::append(&mut fs, &capture(1), &mut buf).unwrap();
    archive::append(&mut fs, &capture(3), &mut buf).unwrap();
    fs.rename(&path("/E0000001.LOG"), &path("/E0000002.LOG")).unwrap();
    assert!(matches!(archive::recover(&mut fs, &mut buf), Err(Error::Invalid(_))));
    assert!(matches!(archive::append(&mut fs, &capture(4), &mut buf), Err(Error::Invalid(_))));
    write_file(&mut fs, "/E0000002.LOG", b"damaged");
    drop(fs);
    let mut reopened = disk.reopen().unwrap().open().unwrap();
    assert!(matches!(archive::recover(&mut reopened, &mut buf), Err(Error::Invalid(_))));
    let first = archive::read_slot(&mut reopened, 0, &mut buf).unwrap();
    assert_eq!(&buf[..first.len], capture(1).as_slice());
}

#[test]
fn archive_invalid_input_and_small_buffers_create_nothing() {
    let mut fs = Volume::empty().open().unwrap();
    let mut buf = vec![0; MAX_BYTES];
    let mut bytes = capture(16);
    assert_eq!(archive::append(&mut fs, &bytes, &mut buf[..3]), Err(Error::BufferTooSmall));
    assert_eq!(archive::recover(&mut fs, &mut buf).err(), Some(Error::NoCapture));
    bytes.pop();
    for bad in [bytes, Vec::new(), vec![1; MAX_BYTES + 1]] {
        assert!(matches!(archive::append(&mut fs, &bad, &mut buf), Err(Error::Invalid(_))));
    }
    assert!(fs.read_dir(&Path::root()).unwrap().is_empty());
    assert_eq!(archive::append(&mut fs, &capture(1), &mut buf), Ok(0));
    assert_eq!(archive::recover(&mut fs, &mut buf[..2]).err(), Some(Error::BufferTooSmall));
    assert!(archive::read_slot(&mut fs, CAPACITY, &mut buf).is_err());
}

#[test]
fn archive_full_refusal_preserves_every_record() {
    let disk = Volume::empty();
    let mut fs = disk.open().unwrap();
    let mut buf = [0; 4096];
    for i in 0..CAPACITY {
        assert_eq!(archive::append(&mut fs, &capture(1 + u64::from(i)), &mut buf), Ok(i));
    }
    assert_eq!(archive::append(&mut fs, &capture(20), &mut buf), Err(Error::Full));
    drop(fs);
    let mut reopened = disk.reopen().unwrap().open().unwrap();
    for i in 0..CAPACITY {
        let found = archive::read_slot(&mut reopened, i, &mut buf).unwrap();
        assert_eq!(&buf[..found.len], capture(1 + u64::from(i)).as_slice());
    }
}

// Inject faults only at the VFS seam. Real exFAT still services all other calls.
#[derive(PartialEq, Clone, Copy)]
enum Mode {
    Short, Zero, Close, StageFlush, RenameBefore, RenameAfter, PublishedFlush,
}

struct Fault {
    inner: ExFatFilesystem,
    mode: Mode,
    opens: u32,
    closes: u32,
    flushes: u32,
}

impl Fault {
    fn new(disk: &Volume, mode: Mode) -> Self {
        Self { inner: disk.open().unwrap(), mode, opens: 0, closes: 0, flushes: 0 }
    }
}

impl FileSystem for Fault {
    fn stat(&mut self, p: &Path) -> V<Stat> {
        self.inner.stat(p)
    }
    fn open(&mut self, p: &Path, f: OpenFlags) -> V<Handle> {
        let h = FileSystem::open(&mut self.inner, p, f)?;
        self.opens += 1;
        Ok(h)
    }
    fn read(&mut self, h: Handle, buf: &mut [u8]) -> V<usize> {
        let n = if self.mode == Mode::Short { buf.len().min(17) } else { buf.len() };
        self.inner.read(h, &mut buf[..n])
    }
    fn write(&mut self, h: Handle, buf: &[u8]) -> V<usize> {
        if self.mode == Mode::Zero {
            return Ok(0);
        }
        let n = if self.mode == Mode::Short { buf.len().min(19) } else { buf.len() };
        self.inner.write(h, &buf[..n])
    }
    fn seek(&mut self, h: Handle, pos: SeekFrom) -> V<u64> {
        self.inner.seek(h, pos)
    }
    fn close(&mut self, h: Handle) -> V<()> {
        self.closes += 1;
        self.inner.close(h)?;
        if self.mode == Mode::Close { Err(VfsError::Io) } else { Ok(()) }
    }
    fn create_dir(&mut self, p: &Path) -> V<()> {
        self.inner.create_dir(p)
    }
    fn read_dir(&mut self, p: &Path) -> V<Vec<DirEntry>> {
        self.inner.read_dir(p)
    }
    fn remove(&mut self, _: &Path) -> V<()> {
        panic!("archive must not remove captures");
    }
    fn rename(&mut self, a: &Path, b: &Path) -> V<()> {
        if self.mode == Mode::RenameBefore {
            return Err(VfsError::Io);
        }
        self.inner.rename(a, b)?;
        if self.mode == Mode::RenameAfter { Err(VfsError::Io) } else { Ok(()) }
    }
    fn flush_cache(&mut self) -> V<()> {
        self.flushes += 1;
        if matches!((self.mode, self.flushes), (Mode::StageFlush, 1) | (Mode::PublishedFlush, 2)) {
            return Err(VfsError::Io);
        }
        self.inner.flush_cache()
    }
}

#[test]
fn archive_handles_short_reads_and_writes() {
    let disk = Volume::empty();
    let mut fs = Fault::new(&disk, Mode::Short);
    let mut scratch = [0; 4096];
    let input = capture(16);
    assert_eq!(archive::append(&mut fs, &input, &mut scratch), Ok(0));
    assert_eq!(fs.opens, fs.closes);
    assert_eq!(fs.flushes, 2);
    let latest = archive::recover(&mut fs, &mut scratch).unwrap();
    assert_eq!(&scratch[..latest.capture.len], input.as_slice());
    assert_eq!(fs.opens, fs.closes);
}

#[test]
fn archive_stage_errors_retire_handles_once_without_publication() {
    for mode in [Mode::Zero, Mode::Close, Mode::StageFlush] {
        let disk = Volume::empty();
        let mut fs = Fault::new(&disk, mode);
        let mut buf = [0; 4096];
        let result = archive::append(&mut fs, &capture(2), &mut buf);
        match mode {
            Mode::Close => assert_eq!(result, Err(Error::Close(VfsError::Io))),
            Mode::Zero => assert!(matches!(result, Err(Error::Invalid(_)))),
            _ => assert_eq!(result, Err(Error::Storage(VfsError::Io))),
        }
        assert_eq!((fs.opens, fs.closes), (1, 1));
        drop(fs);
        let mut restored = disk.reopen().unwrap().open().unwrap();
        assert_eq!(archive::recover(&mut restored, &mut buf).err(), Some(Error::NoCapture));
        assert!(restored.stat(&path("/E0000000.TMP")).is_ok());
    }
}

#[test]
fn archive_uncertain_publication_is_resolved_by_reopen() {
    for mode in [Mode::RenameBefore, Mode::RenameAfter, Mode::PublishedFlush] {
        let disk = Volume::empty();
        let mut buf = [0; 4096];
        let mut fs = Fault::new(&disk, mode);
        assert_eq!(archive::append(&mut fs, &capture(2), &mut buf), Err(Error::PublicationUnknown(0)));
        assert_eq!(fs.opens, fs.closes);
        drop(fs);
        let mut restored = disk.reopen().unwrap().open().unwrap();
        let result = archive::recover(&mut restored, &mut buf);
        if mode == Mode::RenameBefore {
            assert_eq!(result.err(), Some(Error::NoCapture));
        } else {
            let value = result.unwrap();
            assert_eq!((value.staged, value.capture.slot, value.capture.report.count), (0, 0, 2));
        }
    }
}

#[test]
fn archive_actual_exfat_exhaustion_preserves_last_commit() {
    let disk = Volume::empty();
    let mut fs = disk.open().unwrap();
    let data = capture(10_000);
    let mut scratch = vec![0; MAX_BYTES];
    let mut done = 0;
    loop {
        match archive::append(&mut fs, &data, &mut scratch) {
            Ok(slot) => {
                assert_eq!(slot, done);
                done += 1;
            }
            Err(Error::Storage(VfsError::NoSpace)) => break,
            other => panic!("unexpected append result {other:?}"),
        }
    }
    assert!(done > 0 && done < CAPACITY);
    drop(fs);
    let mut fs = disk.reopen().unwrap().open().unwrap();
    scratch.fill(0);
    let found = archive::recover(&mut fs, &mut scratch).unwrap();
    assert_eq!(found.capture.slot, done - 1);
    assert_eq!(&scratch[..found.capture.len], data.as_slice());
    assert_eq!(found.capture.report.count, 10_000);
}
