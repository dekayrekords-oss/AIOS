use crate::archive::{self, Error};
use crate::host::Volume;
use crate::observer::{inspect, verify_stream, Cursor, Event, Segment, Summary, LIMIT, SAMPLES, SEGMENTS};
use crate::timing::PERIOD_NS;
use aios_vfs::{FileSystem, OpenFlags, Path};

fn complete(start: Cursor, events: &[Event]) -> (String, Summary) {
    let mut seg = Segment::begin(start).unwrap();
    for &event in events {
        seg.event(event).unwrap();
    }
    for _ in 0..SAMPLES {
        let due = seg.cursor().due_ns();
        seg.sample(due + 5, due + 20).unwrap();
    }
    seg.finish().unwrap()
}

#[test]
fn lost_releases_are_counted_once_and_never_synthesized() {
    let mut s = Segment::begin(Cursor::START).unwrap();
    s.sample(3_000_005, 4_000_100).unwrap();
    assert_eq!(s.cursor().observed(), 1);
    assert_eq!(s.cursor().due_ns(), 5_000_000);
    let before = s.cursor();
    for (w, e) in [(4_999_999, 5_000_001), (5_000_003, 5_000_002), (u64::MAX, u64::MAX)] {
        assert!(s.sample(w, e).is_err());
        assert_eq!(s.cursor(), before);
    }
    for _ in 1..SAMPLES {
        let due = s.cursor().due_ns();
        s.sample(due, due).unwrap();
    }
    assert!(s.sample(s.cursor().due_ns(), s.cursor().due_ns()).is_err());
    let (text, info) = s.finish().unwrap();
    assert!(text.contains("watch1 sample 0 1000000 3000005 4000100 3\n"));
    assert!(text.contains("watch1 sample 1 5000000 5000000 5000000 0\n"));
    assert_eq!(info.end.due_ns(), (4 + SAMPLES) * PERIOD_NS);
    assert_eq!(inspect(text.as_bytes()), Ok(info));
}

#[test]
fn prefix_checks_are_atomic_and_timeout_cannot_be_erased() {
    let mut s = Segment::begin(Cursor::START).unwrap();
    let zero = Event::Publication([0, 100, 101, 0, 11, 1]);
    s.event(zero).unwrap();
    let before = s.cursor();
    for record in [zero, Event::Publication([2, 130, 131, 0, 12, 0]),
                   Event::Publication([1, 101, 105, 0, 12, 0]),
                   Event::Publication([1, 120, 119, 0, 12, 0]),
                   Event::Publication([1, 120, 123, 0, 12, 8])] {
        assert!(s.event(record).is_err());
        assert_eq!(s.cursor(), before);
    }
    s.event(Event::Timeout).unwrap();
    for e in [Event::Publication([1, 120, 123, 0, 12, 0]), Event::Closed, Event::Timeout] {
        assert!(s.event(e).is_err());
    }
    assert_eq!(s.cursor().publications(), 1);
    assert_eq!(s.cursor().status(), "timeout");
    assert!(s.finish().is_err());
    for bad in [b"timeout 6\n".as_slice(), b"m1 0 1\n", b"m1 00 1 2 0 0 0\n", b"timeout 7"] {
        assert!(Event::parse(bad).is_err());
    }
}

#[test]
fn invalid_closed_and_silent_do_not_imply_timeout() {
    for (events, status) in [(vec![], "open"), (vec![Event::Invalid], "invalid"),
                             (vec![Event::Closed], "closed"), (vec![Event::Timeout], "timeout")] {
        let (bytes, info) = complete(Cursor::START, &events);
        assert_eq!(inspect(bytes.as_bytes()), Ok(info));
        let (_, next) = complete(info.end, &[]);
        assert_eq!(next.end.status(), status);
        assert_eq!(next.end.observed(), 512);
        assert_eq!(next.end.publications(), 0);
    }
}

#[test]
fn reject_forged_grid_even_with_new_checksum() {
    let (bytes, _) = complete(Cursor::START, &[]);
    let (body, _) = bytes.split_once("watch1 end ").unwrap();
    for edit in ["watch1 sample 1 1000000", "watch1 sample 0 1000001", "watch1 sample 0 01000000"] {
        let altered = body.replacen("watch1 sample 0 1000000", edit, 1);
        assert_ne!(altered, body);
        let checksum = crate::compact::binding(altered.as_bytes());
        let forged = format!("{altered}watch1 end {checksum}\n");
        assert!(inspect(forged.as_bytes()).is_err());
    }
    assert!(inspect(&bytes.as_bytes()[..bytes.len() - 1]).is_err());
    assert!(inspect(&vec![0; LIMIT + 1]).is_err());
}

#[test]
fn require_every_segment_in_order_and_same_controller_history() {
    let mut frames = Vec::new();
    let mut start = Cursor::START;
    for i in 0..SEGMENTS {
        let events: &[Event] = if i == 2 { &[Event::Timeout] } else { &[] };
        let (bytes, info) = complete(start, events);
        start = info.end;
        frames.push(bytes);
    }
    // A full volume can now anchor a new one. The single-volume verifier
    // must still reject an extra segment, even when individually valid.
    let (extra, _) = complete(start, &[]);
    assert!(verify_stream((frames.concat() + &extra).as_bytes()).is_err());
    assert_eq!(verify_stream(frames.concat().as_bytes()), Ok(start));
    assert!(verify_stream(frames[..7].concat().as_bytes()).is_err());
    frames.swap(0, 1);
    assert!(verify_stream(frames.concat().as_bytes()).is_err());
    frames.swap(0, 1);
    let second = inspect(frames[1].as_bytes()).unwrap();
    frames[2] = complete(second.end, &[]).0;
    assert!(inspect(frames[2].as_bytes()).is_ok());
    assert!(verify_stream(frames.concat().as_bytes()).is_err());
}

#[test]
fn exfat_separates_names_and_retains_prefix_on_corruption() {
    let disk = Volume::empty();
    let mut buf = vec![0; LIMIT];
    let (a, first) = complete(Cursor::START, &[Event::Publication([0, 2, 3, 0, 0, 0])]);
    let (b, _) = complete(first.end, &[Event::Timeout]);
    {
        let mut fs = disk.open().unwrap();
        assert!(archive::append_observation(&mut fs, b.as_bytes(), &mut buf).is_err());
        assert!(archive::append(&mut fs, a.as_bytes(), &mut buf).is_err());
        assert!(archive::append_compact(&mut fs, a.as_bytes(), &mut buf).is_err());
        assert_eq!(archive::append_observation(&mut fs, a.as_bytes(), &mut []),
                   Err(Error::BufferTooSmall));
        assert_eq!(archive::append_observation(&mut fs, a.as_bytes(), &mut buf), Ok(0));
        assert!(archive::append_observation(&mut fs, a.as_bytes(), &mut buf).is_err());
        assert_eq!(archive::append_observation(&mut fs, b.as_bytes(), &mut buf), Ok(1));
        assert!(archive::read_observation(&mut fs, 1, &mut buf, Cursor::START).is_err());
        assert!(matches!(archive::recover(&mut fs, &mut buf), Err(Error::NoCapture)));
        assert!(matches!(archive::recover_compact(&mut fs, &mut buf), Err(Error::NoCapture)));
        let p = Path::parse("/W0000001.LOG").unwrap();
        let h = fs.open(&p, OpenFlags::TRUNCATE).unwrap();
        assert_eq!(fs.write(h, b"torn").unwrap(), 4);
        fs.close(h).unwrap();
        fs.flush_cache().unwrap();
    }
    let mut fs = disk.reopen().unwrap().open().unwrap();
    assert!(archive::read_observation(&mut fs, 1, &mut buf, first.end).is_err());
    assert!(archive::append_observation(&mut fs, b.as_bytes(), &mut buf).is_err());
    let old = archive::read_observation(&mut fs, 0, &mut buf, Cursor::START).unwrap();
    assert_eq!(old.report, first);
    assert_eq!(&buf[..old.len], a.as_bytes());
}
