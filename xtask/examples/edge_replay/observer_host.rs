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
) -> Result<(), &'static str> {
    let start = Instant::now();
    let mut cursor = Cursor::START;
    for _ in 0..SEGMENTS {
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
        // Even if the writer stalls, the queue can hold the entire finite run.
        output.try_send(record).map_err(|_| "observation writer unavailable")?;
    }
    Ok(())
}

fn persist(input: Receiver<(String, Summary)>) -> Result<Cursor, String> {
    let mut volume = Volume::empty();
    let mut out = BufWriter::new(io::stdout().lock());
    let mut scratch = vec![0u8; LIMIT];
    let mut expected = Cursor::START;
    let mut history = Vec::with_capacity(SEGMENTS);
    for slot in 0..SEGMENTS as u32 {
        let (bytes, summary) = input.recv().map_err(|_| "observation source stopped")?;
        let actual = {
            let mut fs = volume.open()?;
            archive::append_observation(&mut fs, bytes.as_bytes(), &mut scratch)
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
    let mut cursor = Cursor::START;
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

pub fn run() -> Result<(), String> {
    let (events, input) = mpsc::sync_channel(17);
    // This reader is process-scoped. Never join a blocked controller pipe.
    thread::spawn(move || read_events(events));
    let (tx, rx) = mpsc::sync_channel(SEGMENTS);
    let source = thread::spawn(move || acquire(input, tx));
    let saved = persist(rx);
    let acquisition = source.join().map_err(|_| "observation source panic")?;
    let end = saved?;
    acquisition?;
    eprintln!("EDGE_OBSERVER audited={SEGMENTS} samples={} publications={} status={}",
              end.observed(), end.publications(), end.status());
    Ok(())
}

pub fn check() -> Result<(), String> {
    let mut bytes = Vec::new();
    io::stdin().lock().take((LIMIT * SEGMENTS + 1) as u64)
        .read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    let end = observer::verify_stream(&bytes)?;
    writeln!(io::stdout().lock(), "EDGE_OBSERVER verified={SEGMENTS} samples={} publications={} status={}",
             end.observed(), end.publications(), end.status()).map_err(|e| e.to_string())
}
