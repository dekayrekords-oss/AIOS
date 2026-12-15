//! Linux-only fault injection. The child has pipes for AI work, never the log.
//! Only the fixture synchronizes on worker progress. The recording thread has
//! no worker handle, and never waits for a model to finish or restart.
use crate::{analysis, archive, host, timing, trace};
use aios_bus::m1::{self, M1TelemetryRecord};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(15);
const SEGMENT: u64 = 1024;
const START: u64 = 64;
const BACK: u64 = 6 * SEGMENT;
const END: u64 = BACK + SEGMENT;
const PERIOD: u64 = timing::PERIOD_NS;
type Frame = [u8; M1TelemetryRecord::BYTES];

#[derive(Clone, Copy, Debug)]
struct Request {
    generation: u64,
    seq: u64,
    mode: &'static str,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Reply {
    generation: u64,
    seq: u64,
    token: usize,
    target: i64,
}

fn predict(generation: u64, seq: u64, mode: &str, input: &mut impl BufRead) {
    use aios_gguf::model::{argmax, build_rope, rope_table_floats};
    use aios_gguf::{forward, tiny_gguf, CpuCaps, Gguf, KvCache, ScratchLayout, Zone};
    // Use the real M1 GEMV with a normal-phase input, independent of the
    // controller's scripted stall. Then pause between two GGUF decode steps.
    let sample = m1_infer::scripted_plant((seq / START) % 4);
    let advice = m1_infer::infer(sample);
    assert!(advice.publish);
    let mut bytes = [0; 4096];
    let model = Gguf::parse(tiny_gguf(&mut bytes).unwrap()).unwrap();
    let cfg = model.config().unwrap();
    let layout = ScratchLayout::new(&cfg, 4).unwrap();
    let mut floats = vec![0.; layout.total_floats()];
    let mut scratch = layout.split(&mut floats).unwrap();
    let n = rope_table_floats(&cfg, 4);
    let (mut cos, mut sin) = (vec![0.; n], vec![0.; n]);
    let rope = build_rope(&cfg, 4, &mut cos, &mut sin).unwrap();
    let [mut pk, mut pv, mut dk, mut dv] = [[0.; 8]; 4];
    let [mut ek, mut ev] = [[0.; 16]; 2];
    let mut kv = KvCache::new(
        &cfg, &mut pk, &mut pv, &mut dk, &mut dv, &mut ek, &mut ev, 2, 2, 4,
    ).unwrap();
    let mut token = sample.tick as usize;
    for pos in 0..2 {
        kv.begin_token(Zone::Ephemeral).unwrap();
        forward(&model, &cfg, token, pos, &mut kv, &mut scratch, &rope, CpuCaps::BASELINE)
            .unwrap();
        token = argmax(scratch.logits).unwrap();
        assert_eq!(token, sample.tick as usize);
        if pos == 0 {
            eprintln!("ACTIVE {generation} {seq} {token} {mode}");
            match mode {
                "hold" => {
                    let mut gate = String::new();
                    input.read_line(&mut gate).unwrap();
                    assert_eq!(gate, "continue\n");
                }
                "panic" => panic!("intentional edge worker panic after first token"),
                "torn" => {
                    // Leave a plausible prefix without the target or LF.
                    let mut err = std::io::stderr().lock();
                    write!(err, "ANSWER {generation} {seq} {token} ").unwrap();
                    err.flush().unwrap();
                    std::process::exit(86);
                }
                "ok" => {}
                _ => panic!("unknown fixture mode"),
            }
        }
    }
    eprintln!("ANSWER {generation} {seq} {token} {}", advice.target_pos_mm);
}

// Invoked only in an isolated copy of this test executable. Never recurse
// into the parent cases, execute a path from input, or touch external models.
#[test]
#[ignore = "worker entry point for the process tests"]
fn inference_child() {
    assert_eq!(std::env::var("EDGE_TEST_ROLE").unwrap(), "worker");
    let mut input = std::io::stdin().lock();
    loop {
        let mut line = String::new();
        if input.read_line(&mut line).unwrap() == 0 {
            return;
        }
        let mut fields = line.split_ascii_whitespace();
        let generation = fields.next().unwrap().parse().unwrap();
        let seq = fields.next().unwrap().parse().unwrap();
        let mode = fields.next().unwrap();
        assert!(fields.next().is_none());
        predict(generation, seq, mode, &mut input);
    }
}

fn expected(generation: u64, seq: u64) -> Reply {
    let token = ((seq / START) % 4) as usize;
    let target = m1_infer::infer(m1_infer::scripted_plant(token as u64)).target_pos_mm;
    Reply { generation, seq, token, target }
}

fn fresh(r: Reply, generation: u64, request: u64, now: u64) -> bool {
    r.generation == generation && r.seq == request && r.seq <= now
        && matches!(
            m1::freshness(&|| now * PERIOD, r.seq * PERIOD, m1::ADVISOR_MAX_AGE_NS),
            m1::Freshness::Fresh { .. }
        )
}

#[derive(Debug, PartialEq)]
enum End {
    Clean,
    Panic,
    Partial,
}

struct Worker {
    process: Child,
    input: SyncSender<Request>,
    resume: mpsc::Sender<()>,
    started: Receiver<Request>,
    replies: Receiver<Reply>,
    bridge: JoinHandle<End>,
}

impl Worker {
    fn spawn() -> Self {
        let mut process = Command::new(std::env::current_exe().unwrap())
            .env_clear().env("EDGE_TEST_ROLE", "worker")
            .args(["--ignored", "--exact", "resilience::inference_child",
                   "--nocapture", "--test-threads=1"])
            .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped())
            .spawn().unwrap();
        let mut pipe = process.stdin.take().unwrap();
        let mut lines = BufReader::new(process.stderr.take().unwrap());
        let (input, jobs) = mpsc::sync_channel::<Request>(1);
        let (resume, gate) = mpsc::channel();
        let (began, started) = mpsc::channel();
        let (results, replies) = mpsc::channel();
        let bridge = thread::spawn(move || {
            for job in jobs {
                let Request { generation, seq, mode } = job;
                writeln!(pipe, "{generation} {seq} {mode}").unwrap();
                let mut active = String::new();
                lines.read_line(&mut active).unwrap();
                let token = (seq / START) % 4;
                assert_eq!(active, format!("ACTIVE {generation} {seq} {token} {mode}\n"));
                began.send(job).unwrap();
                if mode == "hold" {
                    gate.recv_timeout(LIMIT).expect("test did not release inference");
                    writeln!(pipe, "continue").unwrap();
                }
                let mut answer = String::new();
                if mode == "panic" {
                    lines.read_to_string(&mut answer).unwrap();
                    assert!(answer.contains("intentional edge worker panic after first token"));
                    assert!(!answer.contains("ANSWER"));
                    return End::Panic;
                }
                let n = lines.read_line(&mut answer).unwrap();
                assert_ne!(n, 0);
                if !answer.ends_with('\n') {
                    assert_eq!(answer, format!("ANSWER {generation} {seq} {token} "));
                    return End::Partial;
                }
                let fields: Vec<_> = answer.split_ascii_whitespace().collect();
                assert_eq!(fields.len(), 5);
                assert_eq!(fields[0], "ANSWER");
                let reply = Reply {
                    generation: fields[1].parse().unwrap(),
                    seq: fields[2].parse().unwrap(),
                    token: fields[3].parse().unwrap(),
                    target: fields[4].parse().unwrap(),
                };
                assert_eq!(reply, expected(generation, seq));
                results.send(reply).unwrap();
            }
            End::Clean
        });
        Self { process, input, resume, started, replies, bridge }
    }

    fn active(&self, generation: u64, seq: u64, mode: &'static str) {
        self.input.try_send(Request { generation, seq, mode }).unwrap();
        let job = self.started.recv_timeout(LIMIT).unwrap();
        assert_eq!((job.generation, job.seq, job.mode), (generation, seq, mode));
    }

    fn answer(&self, generation: u64, seq: u64) -> Reply {
        let reply = self.replies.recv_timeout(LIMIT).unwrap();
        assert_eq!(reply, expected(generation, seq));
        reply
    }

    fn finish(mut self, why: End, code: i32) {
        drop(self.input);
        let start = Instant::now();
        let status = loop {
            if let Some(status) = self.process.try_wait().unwrap() {
                break status;
            }
            assert!(start.elapsed() < LIMIT, "worker never exited");
            thread::sleep(Duration::from_millis(2));
        };
        assert_eq!(status.code(), Some(code));
        assert_eq!(self.bridge.join().unwrap(), why);
        assert!(matches!(self.replies.try_recv(), Err(TryRecvError::Disconnected)));
    }
}

fn frame(tick: u64, fallback: bool) -> Frame {
    let jitter = tick % 97;
    let wake = (tick + 1) * PERIOD + jitter;
    let rec = M1TelemetryRecord {
        tick,
        wakeup_ns: wake,
        publish_ns: wake + 1_000 + tick % 997,
        jitter_ns: jitter,
        trace_id: tick + 1,
        flags: if fallback { m1::TELEM_FLAG_STALE_FALLBACK } else { 0 },
        _pad: 0,
    };
    let mut wire = [0; M1TelemetryRecord::BYTES];
    rec.to_bytes(&mut wire).unwrap();
    wire
}

// Never infer missing controller publications from absent AI replies. A
// closed telemetry channel, a gap or a duplicate invalidates the whole segment.
fn receive(rx: &Receiver<Frame>, offset: u64) -> Result<Vec<u8>, &'static str> {
    let mut text = Vec::new();
    let mut export = trace::Export::begin(
        |line: &[u8]| {
            text.extend_from_slice(line);
            true
        }, 0, (offset + 1) * PERIOD, SEGMENT,
    ).ok_or("header")?;
    let mut totals = timing::Totals::default();
    for expected in offset..offset + SEGMENT {
        let wire = rx.recv_timeout(LIMIT).map_err(|_| "telemetry stopped")?;
        let rec = M1TelemetryRecord::from_bytes(&wire).map_err(|_| "frame")?;
        if rec.tick != expected || rec.trace_id != expected + 1 {
            return Err("telemetry discontinuity");
        }
        let due = rec.wakeup_ns.checked_sub(rec.jitter_ns).ok_or("jitter")?;
        let release = timing::Release::at(due, rec.wakeup_ns).ok_or("release")?;
        totals.record(release, Some(rec.publish_ns)).ok_or("publication")?;
        export.tick(due, rec.wakeup_ns, rec.publish_ns, 0, rec.flags.into()).ok_or("record")?;
    }
    export.finish(totals).ok_or("footer")?;
    Ok(text)
}

struct Progress {
    next: u64,
    stale: u64,
    checksum: u64,
}

fn recorder(rx: Receiver<Frame>, progress: mpsc::Sender<Progress>) -> Vec<Vec<u8>> {
    recorder_files(rx, progress, END / SEGMENT)
}

fn recorder_files(
    rx: Receiver<Frame>, progress: mpsc::Sender<Progress>, files: u64,
) -> Vec<Vec<u8>> {
    let mut disk = host::Volume::packed();
    let mut encoded = vec![0; 64 * 1024];
    let mut scratch = vec![0; encoded.len()];
    let mut originals = Vec::new();
    for slot in 0..files {
        let text = receive(&rx, slot * SEGMENT).unwrap();
        let len = host::encode_from(&text[..], &mut encoded).unwrap();
        {
            let mut fs = disk.open().unwrap();
            let index = archive::append_compact(&mut fs, &encoded[..len], &mut scratch).unwrap();
            assert_eq!(index as u64, slot);
        }
        disk = disk.reopen().unwrap();
        scratch.fill(0);
        let mut fs = disk.open().unwrap();
        let recovered = archive::recover_compact(&mut fs, &mut scratch).unwrap();
        let cap = recovered.capture;
        assert_eq!(recovered.staged, 0);
        assert_eq!((cap.slot as u64, cap.len), (slot, len));
        assert_eq!(scratch[..len], encoded[..len]);
        assert_eq!(cap.report.count, SEGMENT);
        assert_eq!(cap.report.slots(), SEGMENT);
        assert_eq!(cap.report.totals.late_outputs, 0);
        let mut restored = Vec::new();
        host::restore_to(&scratch[..len], &mut restored).unwrap();
        assert_eq!(restored, text);
        originals.push(text);
        progress.send(Progress {
            next: (slot + 1) * SEGMENT,
            stale: cap.report.stale,
            checksum: cap.report.checksum,
        }).unwrap();
    }
    // Reopen all slots after the last commit, including older outage segments.
    assert!(matches!(rx.recv_timeout(LIMIT), Err(mpsc::RecvTimeoutError::Disconnected)));
    let disk = disk.reopen().unwrap();
    let mut fs = disk.open().unwrap();
    let mut restored = Vec::new();
    for (slot, original) in originals.iter().enumerate() {
        scratch.fill(0);
        let cap = archive::read_compact_slot(&mut fs, slot as u32, &mut scratch).unwrap();
        let mut out = Vec::new();
        host::restore_to(&scratch[..cap.len], &mut out).unwrap();
        assert_eq!(&out, original);
        restored.push(out);
    }
    restored
}

// Independent grid and checksum oracle. IDs restart at zero per segment,
// while the scheduled release is global across the entire run.
fn verify(segments: Vec<Vec<u8>>, fault: bool, checksums: &[u64]) {
    assert_eq!(segments.len() as u64, END / SEGMENT);
    assert_eq!(segments.len(), checksums.len());
    let mut global = 0;
    for (segment, &checksum) in segments.iter().zip(checksums) {
        let mut lines = segment.split_inclusive(|&b| b == b'\n');
        let header = analysis::fields::<4>(lines.next().unwrap(), b"edge1 start ").unwrap();
        assert_eq!(header, [0, 1_000_000, (global + 1) * 1_000_000, SEGMENT]);
        let mut hash = 14695981039346656037_u64;
        let mut add = |v: u64| {
            for b in v.to_le_bytes() {
                hash = (hash ^ b as u64).wrapping_mul(1099511628211);
            }
        };
        header.into_iter().for_each(&mut add);
        for local in 0..SEGMENT {
            let row = analysis::fields::<6>(lines.next().unwrap(), b"edge1 tick ").unwrap();
            let due = (global + 1) * 1_000_000;
            let wake = due + global % 97;
            let fallback = fault && (START..BACK).contains(&global);
            let flags = if fallback { 2 } else { 0 };
            assert_eq!(row, [local, due, wake, wake + global % 997 + 1000, 0, flags]);
            row.into_iter().for_each(&mut add);
            global += 1;
        }
        let footer = analysis::fields::<4>(lines.next().unwrap(), b"edge1 end ").unwrap();
        [0; 3].into_iter().for_each(&mut add);
        assert_eq!(footer, [0, 0, 0, hash]);
        assert_eq!(hash, checksum);
        assert!(lines.next().is_none());
    }
    assert_eq!(global, END);
}

fn exercise(mode: &'static str) {
    let fault = mode != "ok";
    let mut generation = 1;
    let mut ai = Some(Worker::spawn());
    // Rendezvous so injection cannot precede consumption of the first 64 frames.
    let (send, frames) = mpsc::sync_channel(0);
    let (done, checkpoints) = mpsc::channel();
    let listener = thread::spawn(move || recorder(frames, done));
    let mut latest = None;
    let mut offers = None;
    let mut since = None;
    let mut stall_ms = 0;
    let mut stale = 0;
    let mut checked_stale = 0;
    let mut checksums = Vec::new();
    let (mut queued, mut full, mut offline) = (0, 0, 0);
    let mut code = 0;
    for tick in 0..END {
        if fault && tick == START {
            // The first 64 records are already in flight in slot zero.
            let w = ai.as_ref().unwrap();
            offers = Some(w.input.clone());
            w.active(generation, tick, mode);
            if mode != "hold" {
                let end = if mode == "panic" { End::Panic } else { End::Partial };
                code = if mode == "panic" { 101 } else { 86 };
                ai.take().unwrap().finish(end, code);
            }
            since = Some(Instant::now());
        }
        if fault && tick == BACK {
            // No recovery action until six files have been independently
            // reopened and verified, including 6,080 outage records.
            assert_eq!((checksums.len(), checked_stale), (6, BACK - START));
            drop(offers.take());
            if let Some(w) = ai.as_mut() {
                assert_eq!(mode, "hold");
                assert_eq!((queued, full, offline), (1, BACK - START - 2, 0));
                assert!(w.process.try_wait().unwrap().is_none());
                assert!(matches!(w.replies.try_recv(), Err(TryRecvError::Empty)));
                stall_ms = since.unwrap().elapsed().as_millis();
                assert!(stall_ms >= 6000);
                w.resume.send(()).unwrap();
                let late = w.answer(generation, START);
                let queued_request = w.started.recv_timeout(LIMIT).unwrap();
                assert_eq!(queued_request.seq, START + 1);
                let delayed = w.answer(generation, START + 1);
                for reply in [late, delayed] {
                    assert!(!fresh(reply, generation, reply.seq, tick));
                    assert!(!fresh(reply, generation, tick, tick));
                }
            } else {
                assert_eq!((queued, full, offline), (0, 0, BACK - START - 1));
                generation += 1;
                let old: Reply = latest.unwrap();
                assert!(!fresh(old, generation, old.seq, old.seq));
                ai = Some(Worker::spawn());
            }
        }
        let in_fault = fault && (START..BACK).contains(&tick);
        if in_fault {
            if mode == "hold" {
                // Only pace the experiment. The timestamps in the data are
                // synthetic, and the Linux scheduler is not under test.
                let desired = Duration::from_millis(tick - START);
                thread::sleep(desired.saturating_sub(since.unwrap().elapsed()));
            }
            if tick != START {
                let request = Request { generation, seq: tick, mode: "ok" };
                match offers.as_ref().unwrap().try_send(request) {
                    Ok(()) => queued += 1,
                    Err(TrySendError::Full(_)) => full += 1,
                    Err(TrySendError::Disconnected(_)) => offline += 1,
                }
            }
            if let Some(w) = &ai {
                assert!(matches!(w.replies.try_recv(), Err(TryRecvError::Empty)));
            }
        } else if tick % START == 0 {
            // The test provides a deterministic fresh answer for each
            // healthy 64-ms sample window, including after recovery.
            let w = ai.as_ref().unwrap();
            w.active(generation, tick, "ok");
            latest = Some(w.answer(generation, tick));
        }
        let request = tick / START * START;
        let use_fallback = !fresh(latest.unwrap(), generation, request, tick);
        assert_eq!(use_fallback, in_fault);
        stale += u64::from(use_fallback);
        send.send(frame(tick, use_fallback)).unwrap();
        if (tick + 1) % SEGMENT == 0 {
            let p = checkpoints.recv_timeout(LIMIT).expect("recorder stopped");
            assert_eq!(p.next, tick + 1);
            checked_stale += p.stale;
            assert_eq!(checked_stale, stale);
            checksums.push(p.checksum);
            if in_fault {
                if let Some(w) = ai.as_mut() {
                    assert!(w.process.try_wait().unwrap().is_none());
                }
                println!("EDGE_PROGRESS mode={mode} records={} fallback={} checksum={:016x}",
                         p.next, checked_stale, p.checksum);
            }
        }
    }
    drop(send);
    ai.unwrap().finish(End::Clean, 0);
    verify(listener.join().unwrap(), fault, &checksums);
    let outage = if fault { BACK - START } else { 0 };
    assert_eq!(stale, outage);
    println!("EDGE_ISOLATION mode={mode} status={code} records={END} recovered={END} \
              fallback={stale} files={} generation={generation} full={full} offline={offline} \
              stall_ms={stall_ms} after={}", checksums.len(), END - BACK);
}

#[path = "continuous.rs"]
mod continuous;

mod proof {
    use super::*;

    #[test]
    fn healthy_control() {
        exercise("ok");
    }

    #[test]
    fn stalled_between_tokens() {
        exercise("hold");
    }

    #[test]
    fn panic_mid_inference() {
        exercise("panic");
    }

    #[test]
    fn abrupt_partial_reply() {
        exercise("torn");
    }

    #[test]
    fn stale_wrong_request_and_old_generation_are_rejected() {
        let reply = expected(9, 64);
        assert!(fresh(reply, 9, 64, 164));
        assert!(!fresh(reply, 9, 64, 165));
        assert!(!fresh(reply, 9, 64, 63));
        assert!(!fresh(reply, 9, 65, 65));
        assert!(!fresh(reply, 10, 64, 64));
    }

    #[test]
    fn missing_or_repeated_telemetry_is_not_continuity() {
        for (ids, error) in [
            (vec![], "telemetry stopped"),
            (vec![0, 1, 2], "telemetry stopped"),
            (vec![0, 2], "telemetry discontinuity"),
            (vec![0, 1, 1], "telemetry discontinuity"),
            (vec![1, 0], "telemetry discontinuity"),
        ] {
            let (tx, stream) = mpsc::channel();
            for id in ids {
                tx.send(frame(id, true)).unwrap();
            }
            drop(tx);
            assert_eq!(receive(&stream, 0).unwrap_err(), error);
        }
    }
}
