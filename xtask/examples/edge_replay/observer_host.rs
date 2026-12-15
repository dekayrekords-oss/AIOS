//! A bounded autonomous scheduler monitor. The finite capture process owns
//! stdin. A pipe left open but silent cannot delay acquisition or process exit.
use crate::archive;
use crate::host::Volume;
use crate::observer::{self, Cursor, Event, Segment, Summary, LIMIT, SAMPLES, SEGMENTS};
use crate::trace::LINE_CAP;
use std::io::{self, BufRead, BufWriter, Read, Write};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

fn read_events(tx: SyncSender<Event>) {
    let mut input = io::stdin().lock();
    let mut line = Vec::with_capacity(LINE_CAP + 1);
    loop {
        line.clear();
        let event = match (&mut input).take(LINE_CAP as u64 + 1).read_until(b'\n', &mut line) {
            Ok(0) => Event::Closed,
            Ok(n) if n <= LINE_CAP => match Event::parse(&line) {
                Ok(e @ (Event::Publication(_) | Event::Timeout)) => e,
                _ => Event::Invalid,
            },
            _ => Event::Invalid,
        };
        if tx.send(event).is_err() || !matches!(event, Event::Publication(_)) {
            return;
        }
    }
}

fn elapsed(start: Instant) -> Result<u64, &'static str> {
    start.elapsed().as_nanos().try_into().map_err(|_| "observer clock overflow")
}

fn acquire(
    input: Receiver<Event>, output: SyncSender<(String, Summary)>,
    count: usize,
) -> Result<(), &'static str> {
    let start = Instant::now();
    let mut cursor = Cursor::START;
    for _ in 0..count {
        let mut seg = Segment::begin(cursor)?;
        for _ in 0..SAMPLES {
            // A full script has 16 publications and at most one terminal event.
            // Quarantine invalid input. It must never stop the sampling clock.
            if seg.cursor().accepting_events() {
                for event in input.try_iter().take(17) {
                    if seg.event(event).is_err() {
                        seg.event(Event::Invalid)?;
                    }
                    if !seg.cursor().accepting_events() {
                        break;
                    }
                }
            }
            let due = seg.cursor().due_ns();
            let wake = loop {
                let now = elapsed(start)?;
                if now >= due {
                    break now;
                }
                thread::sleep(Duration::from_nanos(due - now));
            };
            thread::yield_now();
            seg.sample(wake, elapsed(start)?)?;
        }
        let record = seg.finish()?;
        cursor = record.1.end;
        // Buffered for four full windows. A longer backlog fails explicitly.
        output.try_send(record).map_err(|_| "observation writer unavailable")?;
    }
    Ok(())
}

fn persist(
    input: &Receiver<(String, Summary)>, anchor: Cursor,
) -> Result<Cursor, String> {
    let mut volume = Volume::empty();
    let mut out = BufWriter::new(io::stdout().lock());
    let mut scratch = vec![0u8; LIMIT];
    let mut expected = anchor;
    let mut history = Vec::with_capacity(SEGMENTS);
    for slot in 0..SEGMENTS as u32 {
        let (bytes, summary) = input.recv().map_err(|_| "observation source stopped")?;
        let actual = {
            let mut fs = volume.open()?;
            archive::append_window(&mut fs, bytes.as_bytes(), &mut scratch, anchor)
                .map_err(|e| format!("append observation: {e:?}"))?
        };
        if actual != slot {
            return Err("unexpected observation slot".into());
        }
        volume = volume.reopen()?;
        scratch.fill(0);
        let mut fs = volume.open()?;
        let file = archive::read_observation(&mut fs, slot, &mut scratch, expected)
            .map_err(|e| format!("reopen observation: {e:?}"))?;
        if file.report != summary || &scratch[..file.len] != bytes.as_bytes() {
            return Err("observation readback differs".into());
        }
        expected = summary.end;
        history.push(summary);
        out.write_all(&scratch[..file.len]).and_then(|_| out.flush()).map_err(|e| e.to_string())?;
    }
    // Read all earlier slots from the final sectors, with no surviving handles.
    let final_volume = volume.reopen()?;
    let mut fs = final_volume.open()?;
    let mut cursor = anchor;
    for (slot, summary) in history.into_iter().enumerate() {
        let file = archive::read_observation(&mut fs, slot as u32, &mut scratch, cursor)
            .map_err(|e| format!("audit observations: {e:?}"))?;
        if file.report != summary {
            return Err("earlier observation changed".into());
        }
        cursor = summary.end;
    }
    Ok(cursor)
}

pub fn windows(arg: Option<std::ffi::OsString>) -> Result<usize, &'static str> {
    let Some(value) = arg else { return Ok(observer::DEFAULT_WINDOWS) };
    let raw = value.to_str().ok_or("invalid observation count")?;
    let count: usize = raw.parse().map_err(|_| "invalid observation count")?;
    if !(1..=observer::MAX_WINDOWS).contains(&count) || count.to_string() != raw {
        return Err("expected 1 to 300 observation windows");
    }
    Ok(count)
}

pub fn run(windows: usize) -> Result<(), String> {
    let (events, input) = mpsc::sync_channel(17);
    // This reader is process-scoped. Never join a blocked controller pipe.
    thread::spawn(move || read_events(events));
    let (tx, rx) = mpsc::sync_channel(SEGMENTS * observer::DEFAULT_WINDOWS);
    let count = windows * SEGMENTS;
    let source = thread::spawn(move || acquire(input, tx, count));
    let saved = (0..windows).try_fold(Cursor::START, |cursor, _| persist(&rx, cursor));
    drop(rx);
    let acquisition = source.join().map_err(|_| "observation source panic")?;
    let end = saved?;
    acquisition?;
    eprintln!("EDGE_OBSERVER audited={count} samples={} publications={} status={}",
              end.observed(), end.publications(), end.status());
    Ok(())
}

pub fn verify(mut input: impl BufRead, windows: usize) -> Result<Cursor, String> {
    let mut bytes = Vec::with_capacity(LIMIT * SEGMENTS);
    let mut cursor = Cursor::START;
    for _ in 0..windows {
        bytes.clear();
        let mut stream = (&mut input).take((LIMIT * SEGMENTS + 1) as u64);
        let mut ends = 0;
        while ends < SEGMENTS {
            let pos = bytes.len();
            if stream.read_until(b'\n', &mut bytes).map_err(|e| e.to_string())? == 0 {
                return Err("missing or oversized observation window".into());
            }
            if bytes[pos..].starts_with(b"watch1 end ") {
                ends += 1;
            }
        }
        cursor = observer::verify_window(&bytes, cursor)?;
    }
    if !input.fill_buf().map_err(|e| e.to_string())?.is_empty() {
        return Err("trailing observation data".into());
    }
    Ok(cursor)
}

pub fn check(windows: usize) -> Result<(), String> {
    let end = verify(io::stdin().lock(), windows)?;
    let count = windows * SEGMENTS;
    writeln!(io::stdout().lock(), "EDGE_OBSERVER verified={count} samples={} publications={} status={}",
             end.observed(), end.publications(), end.status()).map_err(|e| e.to_string())
}

#[cfg(test)]
mod rotation {
    use super::*;
    use std::io::Cursor as Input;

    fn segment(start: Cursor) -> (String, Summary) {
        let mut s = Segment::begin(start).unwrap();
        if start == Cursor::START {
            s.event(Event::Publication([0, 10, 11, 0, 0, 0])).unwrap();
            s.event(Event::Timeout).unwrap();
        }
        for _ in 0..SAMPLES {
            let due = s.cursor().due_ns();
            s.sample(due + 1, due + 2).unwrap();
        }
        s.finish().unwrap()
    }

    #[test]
    fn duration_is_bounded_before_reading_or_starting_a_source() {
        assert_eq!(windows(None), Ok(4));
        for n in [1, 4, 300] {
            assert_eq!(windows(Some(n.to_string().into())), Ok(n));
        }
        for bad in ["0", "-2", "301", "01", "1 ", "+1", "", "999999999999999999999999"] {
            assert!(windows(Some(bad.into())).is_err());
        }
    }

    #[test]
    fn reject_truncated_extended_replayed_and_discontinuous_windows() {
        let mut all = Vec::new();
        let mut start = Cursor::START;
        let mut first_len = 0;
        for i in 0..2 * SEGMENTS {
            let (bytes, summary) = segment(start);
            all.extend_from_slice(bytes.as_bytes());
            start = summary.end;
            if i + 1 == SEGMENTS {
                first_len = all.len();
            }
        }
        assert_eq!(verify(Input::new(&all), 2), Ok(start));
        assert_eq!(start.observed(), 4096);
        assert_eq!(start.status(), "timeout");
        assert_eq!(start.publications(), 1);
        assert!(verify(Input::new(&all), 1).is_err());
        assert!(verify(Input::new(&all), 3).is_err());
        assert!(verify(Input::new(&all[..all.len() - 1]), 2).is_err());
        let duplicate = all[..first_len].repeat(2);
        assert!(verify(Input::new(duplicate), 2).is_err());
        assert!(verify(Input::new(&all[first_len..]), 1).is_err());
        assert!(verify(Input::new(vec![0; LIMIT * SEGMENTS + 1]), 1).is_err());
    }

    #[test]
    fn fresh_volume_requires_the_previous_audited_cursor() {
        let mut cursor = Cursor::START;
        let mut scratch = vec![0; LIMIT];
        let disk = Volume::empty();
        {
            let mut fs = disk.open().unwrap();
            for index in 0..SEGMENTS {
                let (text, summary) = segment(cursor);
                let slot = archive::append_observation(&mut fs, text.as_bytes(), &mut scratch).unwrap();
                assert_eq!(slot as usize, index);
                cursor = summary.end;
            }
            let (next, _) = segment(cursor);
            assert!(archive::append_observation(&mut fs, next.as_bytes(), &mut scratch).is_err());
        }
        let mut expected = Cursor::START;
        let mut fs = disk.reopen().unwrap().open().unwrap();
        for i in 0..SEGMENTS as u32 {
            expected = archive::read_observation(&mut fs, i, &mut scratch, expected).unwrap().report.end;
        }
        assert_eq!(expected, cursor);
        let next = Volume::empty();
        let (text, info) = segment(expected);
        {
            let mut fs = next.open().unwrap();
            assert!(archive::append_observation(&mut fs, text.as_bytes(), &mut scratch).is_err());
            assert!(archive::append_window(&mut fs, text.as_bytes(), &mut scratch, info.end).is_err());
            assert_eq!(archive::append_window(&mut fs, text.as_bytes(), &mut scratch, expected), Ok(0));
        }
        let mut fs = next.reopen().unwrap().open().unwrap();
        let file = archive::read_observation(&mut fs, 0, &mut scratch, expected).unwrap();
        assert_eq!(file.report, info);
        assert_eq!(file.report.end.status(), "timeout");
        assert_eq!(file.report.end.publications(), 1);
    }
}
