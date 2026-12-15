//! Exercise the shipped CLI with the same unedited controller loop as the
//! boundary tests. Only the host transport is tapped. No synthetic outputs.
use super::{exercise_with_tap, M1TelemetryRecord};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

const EXE: &str = "target/release/examples/edge_archive";

struct Monitor {
    child: Child,
    pipe: Option<ChildStdin>,
    out: BufReader<ChildStdout>,
    data: String,
    windows: usize,
}

impl Monitor {
    fn start() -> Self {
        Self::start_with(false)
    }

    fn start_with(default_length: bool) -> Self {
        let mut cmd = Command::new(EXE);
        cmd.arg("--observe");
        if !default_length {
            cmd.arg("1");
        }
        let windows = if default_length { 4 } else { 1 };
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped())
            .stderr(Stdio::piped()).spawn().unwrap();
        let pipe = child.stdin.take();
        let out = BufReader::new(child.stdout.take().unwrap());
        let mut mon = Self { child, pipe, out, data: String::new(), windows };
        // Establish a committed baseline without any controller input.
        mon.segment();
        assert_eq!(mon.data.matches("watch1 sample ").count(), 256);
        assert!(!mon.data.contains("watch1 m1 "));
        mon
    }

    fn segment(&mut self) {
        loop {
            let before = self.data.len();
            assert_ne!(self.out.read_line(&mut self.data).unwrap(), 0);
            if self.data[before..].starts_with("watch1 end ") {
                break;
            }
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        self.pipe.as_mut().unwrap().write_all(bytes).unwrap();
    }

    fn finish(mut self, count: usize, status: &str) -> String {
        // Keep the parent's write end open even while waiting for process exit.
        // A reader waiting for a line terminator or EOF will fail the CI timeout.
        self.out.read_to_string(&mut self.data).unwrap();
        let result = self.child.wait().unwrap();
        let mut log = String::new();
        self.child.stderr.take().unwrap().read_to_string(&mut log).unwrap();
        assert!(result.success(), "{log}");
        let files = self.windows * 8;
        let samples = self.windows * 2048;
        let summary = format!("samples={samples} publications={count} status={status}");
        assert_eq!(log.trim(), format!("EDGE_OBSERVER audited={files} {summary}"));
        let mut cmd = Command::new(EXE);
        cmd.arg("--check-observations");
        if self.windows == 1 {
            cmd.arg("1");
        }
        let mut pass = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        pass.stdin.take().unwrap().write_all(self.data.as_bytes()).unwrap();
        let reply = pass.wait_with_output().unwrap();
        assert!(reply.status.success());
        assert_eq!(reply.stdout, format!("EDGE_OBSERVER verified={files} {summary}\n").as_bytes());
        self.data
    }
}

fn message(r: &M1TelemetryRecord) -> String {
    format!("m1 {} {} {} {} {} {}\n", r.tick, r.wakeup_ns, r.publish_ns,
            r.jitter_ns, r.trace_id, r.flags)
}

// Independent arithmetic and checksum oracle over the actual reopened text.
fn audit(data: &str, records: &[M1TelemetryRecord], status: &str, windows: u64) {
    let mut seq = 0;
    let mut due = 1_000_000u64;
    let mut previous = 0;
    let mut max_gap = 0;
    let mut missed = 0;
    let mut worst_yield = 0;
    let mut files = 0;
    let mut published = 0;
    let mut last = 0;
    let mut state = 0;
    let mut after = 0;
    let mut later_files = 0;
    let mut whole_after = false;
    let mut hash = None;
    for line in data.split_inclusive('\n') {
        if let Some(footer) = line.strip_prefix("watch1 end ") {
            assert_eq!(hash.take().unwrap(), footer.trim_end().parse::<u64>().unwrap());
            files += 1;
            assert_eq!(seq, files * 256);
            if whole_after {
                later_files += 1;
            }
            continue;
        }
        if line.starts_with("watch1 start ") {
            assert!(hash.is_none());
            assert_eq!(line, format!("watch1 start {seq} {due} {published} {last} {state}\n"));
            whole_after = state == 7;
            hash = Some(0xcbf2_9ce4_8422_2325u64);
        } else if let Some(row) = line.strip_prefix("watch1 sample ") {
            let v: Vec<u64> = row.trim_end().split(' ').map(|s| s.parse().unwrap()).collect();
            assert_eq!(v.len(), 5);
            assert_eq!((v[0], v[1]), (seq, due));
            assert!(v[2] >= due && v[3] >= v[2] && v[2] > previous);
            assert_eq!(v[4], (v[3] - due) / 1_000_000);
            max_gap = max_gap.max(v[2] - previous);
            worst_yield = worst_yield.max(v[3] - v[2]);
            previous = v[2];
            due += (v[4] + 1) * 1_000_000;
            missed += v[4];
            seq += 1;
            if state == 7 {
                after += 1;
            }
        } else if let Some(event) = line.strip_prefix("watch1 m1 ") {
            assert_eq!(state, 0);
            let r = &records[published];
            assert_eq!(format!("m1 {event}"), message(r));
            last = r.publish_ns;
            published += 1;
        } else {
            assert_eq!(state, 0);
            assert_eq!(published, records.len());
            state = match line {
                "watch1 timeout 7\n" => 7,
                "watch1 closed\n" => 1,
                "watch1 invalid\n" => 2,
                _ => panic!("unknown observation"),
            };
        }
        let h = hash.as_mut().unwrap();
        for b in line.bytes() {
            *h = (*h ^ u64::from(b)).wrapping_mul(1_099_511_628_211);
        }
    }
    assert!(hash.is_none());
    assert_eq!((seq, files, published), (2048 * windows, 8 * windows, records.len()));
    assert_eq!(state, match status {
        "open" => 0, "closed" => 1, "invalid" => 2, "timeout" => 7, _ => unreachable!(),
    });
    if state == 7 {
        assert!(after >= 1024 && later_files >= 4);
    } else {
        assert_eq!(after, 0);
    }
    println!("EDGE_WATCH status={status} published={published} samples={seq} files={files} after={after} later_files={later_files} skipped={missed} max_gap_ns={max_gap} max_yield_ns={worst_yield}");
}

fn controlled(at: u64, absent: u32, expected: usize, timeout: bool) {
    let mut mon = Monitor::start();
    let mut tapped = Vec::new();
    let outcome = exercise_with_tap(at, absent, Some(&mut |raw: &[u8]| {
        let r = M1TelemetryRecord::from_bytes(raw).unwrap();
        assert_eq!(r._pad, 0);
        mon.send(message(&r).as_bytes());
        tapped.push(r);
        if tapped.len() == expected {
            // Host-only synchronization barrier. The loop has not returned yet.
            // Wait for the entire prefix to come back from reopened sectors.
            while mon.data.matches("watch1 m1 ").count() < expected {
                mon.segment();
            }
            assert!(!mon.data.contains("watch1 timeout"));
        }
    }));
    assert_eq!(tapped, outcome.records);
    assert_eq!(tapped.len(), expected);
    let status = if timeout {
        assert_eq!(outcome.attempts[expected], 4001);
        let Err(code) = outcome.result else { panic!("missing controller timeout") };
        assert_eq!(code, 7);
        mon.send(format!("timeout {code}\n").as_bytes());
        "timeout"
    } else {
        assert!(outcome.result.is_ok());
        assert_eq!(outcome.attempts[at as usize], 4001);
        "open"
    };
    println!("EDGE_TAP tick={at} prefix_before_return={expected} timeout={timeout}");
    let data = mon.finish(expected, status);
    audit(&data, &tapped, status, 1);
}

#[test]
fn no_initial_advice() {
    controlled(0, u32::MAX, 0, true);
}

#[test]
fn timeout_after_two_real_publications() {
    controlled(2, 4001, 2, true);
}

#[test]
fn timeout_after_four_stale_holds() {
    controlled(8, u32::MAX, 12, true);
}

#[test]
fn last_permitted_reply_does_not_report_timeout() {
    controlled(2, 4000, 16, false);
}

#[test]
fn partial_line_left_open() {
    let mut mon = Monitor::start();
    mon.send(b"timeout 7");
    audit(&mon.finish(0, "open"), &[], "open", 1);
}

#[test]
fn clean_eof() {
    let mut mon = Monitor::start();
    drop(mon.pipe.take());
    audit(&mon.finish(0, "closed"), &[], "closed", 1);
}

#[test]
fn duplicate_does_not_stop_capture_or_impersonate_timeout() {
    let mut mon = Monitor::start();
    let r = M1TelemetryRecord {
        tick: 0, wakeup_ns: 12, publish_ns: 13, jitter_ns: 0, trace_id: 99, flags: 0, _pad: 0,
    };
    mon.send(message(&r).as_bytes());
    mon.send(message(&r).as_bytes());
    mon.send(b"timeout 7\n");
    audit(&mon.finish(1, "invalid"), &[r], "invalid", 1);
}

use std::cell::Cell;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

thread_local! {
    // Only the paced case enables this in the simulated wait endpoint.
    static PACE: Cell<Option<(Instant, u64, u64)>> = const { Cell::new(None) };
}

pub(super) fn pace(due: u64) {
    let Some((origin, base, waits)) = PACE.with(Cell::get) else { return };
    let count = waits + 1;
    assert_eq!(due - base, count * 1_000_000);
    let target = Duration::from_millis(count);
    loop {
        let now = origin.elapsed();
        if now >= target {
            break;
        }
        thread::sleep(target - now);
    }
    PACE.with(|p| p.set(Some((origin, base, count))));
}

// Drain reopened segments in the foreground while the real M1 loop is
// paced in its own thread. Never let stdout backpressure stand in for a stall.
pub(super) fn paced_timeout() {
    let mut mon = Monitor::start_with(true);
    let mut pipe = mon.pipe.take().unwrap();
    let (confirm, ack) = mpsc::sync_channel::<()>(1);
    let control = thread::spawn(move || {
        let mut tapped = Vec::new();
        let outcome = exercise_with_tap(2, 4001, Some(&mut |raw: &[u8]| {
            let r = M1TelemetryRecord::from_bytes(raw).unwrap();
            pipe.write_all(message(&r).as_bytes()).unwrap();
            tapped.push(r);
            if tapped.len() == 2 {
                ack.recv_timeout(Duration::from_secs(5)).unwrap();
                PACE.with(|p| p.set(Some((Instant::now(), r.publish_ns, 0))));
            }
        }));
        let stop = Instant::now();
        let (origin, _, waits) = PACE.with(|p| p.take()).unwrap();
        assert_eq!((waits, outcome.attempts[2]), (4001, 4001));
        assert!(stop.duration_since(origin) >= Duration::from_millis(4001));
        assert_eq!(tapped, outcome.records);
        assert_eq!(tapped.len(), 2);
        let Err(code) = outcome.result else { panic!("expected error 7") };
        assert_eq!(code, 7);
        writeln!(pipe, "timeout {code}").unwrap();
        (pipe, tapped, origin, stop)
    });
    while mon.data.matches("watch1 m1 ").count() < 2 {
        mon.segment();
    }
    assert!(!mon.data.contains("watch1 timeout"));
    confirm.send(()).unwrap();
    let mut receipts = Vec::new();
    while !mon.data.contains("watch1 timeout 7\n") {
        mon.segment();
        receipts.push(Instant::now());
    }
    let (pipe, records, start, stop) = control.join().unwrap();
    let during = receipts.iter().filter(|&&t| start <= t && t < stop).count();
    assert!(during >= 8, "only {during} verified segment receipts during the wait");
    mon.pipe = Some(pipe);
    let data = mon.finish(2, "timeout");
    audit(&data, &records, "timeout", 4);
    let (before, after) = data.split_once("watch1 timeout 7\n").unwrap();
    let wakes: Vec<u64> = after.lines().filter_map(|line| {
        line.strip_prefix("watch1 sample ").map(|s| s.split(' ').nth(2).unwrap().parse().unwrap())
    }).collect();
    let span = wakes.last().unwrap() - wakes[0];
    assert!(span >= 1_000_000_000);
    let prior = before.matches("watch1 sample ").count();
    assert_eq!(prior + wakes.len(), 8192);
    assert!(prior > 4096 && wakes.len() >= 1024);
    let ms = stop.duration_since(start).as_millis();
    println!("EDGE_PACED waits=4001 error=7 elapsed_ms={ms} prefix=2 verified_during={during} before={prior} after={} post_span_ns={span} total=8192 audited=32", wakes.len());
}
