//! The source never gets a fault script, a child handle, or an instruction
//! to pause for inference. Only the test coordinator observes checkpoints.
use super::*;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

const FILES: u64 = 10;
const SAMPLES: u64 = FILES * SEGMENT;

enum Update {
    Advice(Reply),
    Generation(u64),
}

struct Observed {
    fallback: Vec<bool>,
    full: usize,
    expired: usize,
    replayed: usize,
    accepted: [usize; 2],
    gaps: Vec<Duration>,
    elapsed: Duration,
}

// This thread knows the telemetry grid and the age limit, but has no access
// to the injected faults or the coordinator's blocking control channels.
fn source(
    frames: SyncSender<Frame>,
    request: SyncSender<u64>,
    inbox: Receiver<Update>,
    sent: Arc<AtomicU64>,
) -> Observed {
    let mut obs = Observed {
        fallback: Vec::with_capacity(SAMPLES as usize),
        full: 0, expired: 0, replayed: 0, accepted: [0, 0],
        gaps: Vec::with_capacity(SAMPLES as usize - 1),
        elapsed: Duration::ZERO,
    };
    let mut generation = 1;
    let mut latest: Option<Reply> = None;
    let begin = Instant::now();
    let mut previous = begin;
    for seq in 0..SAMPLES {
        thread::sleep(Duration::from_nanos(seq * PERIOD).saturating_sub(begin.elapsed()));
        for update in inbox.try_iter() {
            match update {
                Update::Generation(next) => {
                    assert!(next > generation);
                    generation = next;
                    latest = None;
                }
                Update::Advice(r) => {
                    if r.generation != generation {
                        obs.replayed += 1;
                    } else if !fresh(r, generation, r.seq, seq) {
                        obs.expired += 1;
                    } else if latest.is_none_or(|v| v.seq < r.seq) {
                        latest = Some(r);
                        obs.accepted[generation as usize - 1] += 1;
                    }
                }
            }
        }
        if seq % 16 == 0 {
            match request.try_send(seq) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => obs.full += 1,
                Err(TrySendError::Disconnected(_)) => {}
            }
        }
        let fallback = !latest.is_some_and(|v| fresh(v, generation, v.seq, seq));
        frames.send(frame(seq, fallback)).unwrap();
        sent.store(seq + 1, Ordering::Release);
        let now = Instant::now();
        if seq > 0 {
            obs.gaps.push(now.duration_since(previous));
        }
        previous = now;
        obs.fallback.push(fallback);
    }
    obs.elapsed = begin.elapsed();
    obs
}

struct Fixture {
    queries: Receiver<u64>,
    mailbox: mpsc::Sender<Update>,
    commits: Receiver<Progress>,
    evidence: Vec<Progress>,
    cursor: Arc<AtomicU64>,
}

impl Fixture {
    fn remember(&mut self, progress: Progress) {
        assert_eq!(progress.next, (self.evidence.len() as u64 + 1) * SEGMENT);
        self.evidence.push(progress);
    }

    // Simulate an available service. The writer does not wait during
    // inference, fault activation, shutdown, or process creation.
    fn healthy(&mut self, ai: &Worker, generation: u64, until: usize) -> Reply {
        let start = Instant::now();
        let mut last = None;
        while self.evidence.len() < until {
            assert!(start.elapsed() < LIMIT);
            if let Ok(p) = self.commits.try_recv() {
                self.remember(p);
                continue;
            }
            match self.queries.recv_timeout(Duration::from_millis(5)) {
                Ok(seq) => {
                    ai.active(generation, seq, "ok");
                    let reply = ai.answer(generation, seq);
                    // The source may finish between its final query and reply.
                    if self.mailbox.send(Update::Advice(reply)).is_err() {
                        assert_eq!(self.cursor.load(Ordering::Acquire), SAMPLES);
                    }
                    last = Some(reply);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let p = self.commits.recv_timeout(LIMIT).unwrap();
                    self.remember(p);
                }
            }
        }
        last.expect("no inference while serving requests")
    }

    fn through(&mut self, until: usize) {
        while self.evidence.len() < until {
            let p = self.commits.recv_timeout(LIMIT).expect("archive stopped in an outage");
            self.remember(p);
        }
    }

    fn count(&self) -> u64 {
        self.cursor.load(Ordering::Acquire)
    }
}

fn compare(records: &[Vec<u8>], commits: &[Progress], flags: &[bool]) {
    assert_eq!(records.len(), FILES as usize);
    assert_eq!(commits.len(), records.len());
    let mut index = 0;
    for (rows, progress) in records.iter().zip(commits) {
        let mut lines = rows.split_inclusive(|&b| b == b'\n');
        let header = analysis::fields::<4>(lines.next().unwrap(), b"edge1 start ").unwrap();
        assert_eq!(header, [0, 1_000_000, (index + 1) * 1_000_000, SEGMENT]);
        let mut count = 0;
        for local in 0..SEGMENT {
            let fields = analysis::fields::<6>(lines.next().unwrap(), b"edge1 tick ").unwrap();
            let due = (index + 1) * 1_000_000;
            let wake = due + index % 97;
            let stale = flags[index as usize];
            count += u64::from(stale);
            assert_eq!(fields, [
                local, due, wake, wake + 1000 + index % 997, 0, if stale { 2 } else { 0 },
            ]);
            index += 1;
        }
        let footer = analysis::fields::<4>(lines.next().unwrap(), b"edge1 end ").unwrap();
        assert_eq!(footer, [0, 0, 0, progress.checksum]);
        assert!(lines.next().is_none());
        assert_eq!((progress.next, progress.stale), (index, count));
        println!("EDGE_STREAM_FILE through={index} stale={count} checksum={:016x}",
                 progress.checksum);
    }
    assert_eq!(index, SAMPLES);
    assert_eq!(index as usize, flags.len());
}

#[test]
fn independent_source_survives_unannounced_failures() {
    let (frames, rx) = mpsc::sync_channel(0);
    let (checkpoint, commits) = mpsc::channel();
    let (request, queries) = mpsc::sync_channel(1);
    let (mailbox, inbox) = mpsc::channel();
    let position = Arc::new(AtomicU64::new(0));
    let mut f = Fixture {
        queries, mailbox, commits, evidence: Vec::new(), cursor: position.clone(),
    };
    let mut ai = Worker::spawn();
    let recording = thread::spawn(move || recorder_files(rx, checkpoint, FILES));
    let emitting = thread::spawn(move || source(frames, request, inbox, position));

    f.healthy(&ai, 1, 1);
    let blocked = f.queries.recv_timeout(LIMIT).unwrap();
    ai.active(1, blocked, "hold");
    let before = f.count();
    let since = Instant::now();
    f.through(6);
    let during = f.count();
    let held_ms = since.elapsed().as_millis();
    assert!(during - before >= 4096);
    assert!(ai.process.try_wait().unwrap().is_none());
    assert!(matches!(ai.replies.try_recv(), Err(TryRecvError::Empty)));
    ai.resume.send(()).unwrap();
    let late = ai.answer(1, blocked);
    assert!(!fresh(late, 1, blocked, during));
    f.mailbox.send(Update::Advice(late)).unwrap();

    let prior = f.healthy(&ai, 1, 7);
    let interrupted = f.queries.recv_timeout(LIMIT).unwrap();
    ai.active(1, interrupted, "panic");
    ai.finish(End::Panic, 101);
    let dead = f.count();
    f.through(9);
    let restart = f.count();
    assert!(restart - dead >= 1024);
    f.mailbox.send(Update::Generation(2)).unwrap();
    f.mailbox.send(Update::Advice(prior)).unwrap();
    let replacement = Worker::spawn();
    f.healthy(&replacement, 2, 10);
    replacement.finish(End::Clean, 0);

    let mut observed = emitting.join().unwrap();
    let recovered = recording.join().unwrap();
    assert_eq!(f.count(), SAMPLES);
    compare(&recovered, &f.evidence, &observed.fallback);
    let flags = &observed.fallback;
    assert!(flags[..SEGMENT as usize].contains(&false));
    assert!(flags[(before + 101) as usize..during as usize].iter().all(|&x| x));
    assert!(flags[during as usize..dead as usize].contains(&false));
    assert!(flags[(dead + 101) as usize..restart as usize].iter().all(|&x| x));
    assert!(flags[restart as usize..].contains(&false));
    assert!(observed.accepted.iter().all(|&n| n > 0));
    assert!(observed.full > 0 && observed.expired > 0);
    assert_eq!(observed.replayed, 1);

    // These gaps are real host rendezvous intervals, including scheduling
    // and the storage work. They are distinct from the synthetic release grid.
    observed.gaps.sort_unstable();
    let n = observed.gaps.len();
    assert_eq!(n as u64, SAMPLES - 1);
    let p99 = observed.gaps[(n * 99).div_ceil(100) - 1].as_micros();
    let worst = observed.gaps.last().unwrap().as_micros();
    println!("EDGE_STREAM sent={SAMPLES} restored={SAMPLES} files={FILES} \
              stalled={} dead={} child_status=101 replacement_status=0 old_rejected=1",
             during - before, restart - dead);
    let delay = |from: u64| flags[from as usize..].iter().position(|&x| !x).unwrap();
    println!("EDGE_WINDOWS blocked_at={before} resumed_at={during} dead_at={dead} \
              restarted_at={restart} fresh_after_hold={} fresh_after_restart={}",
             delay(during), delay(restart));
    println!("EDGE_STREAM_AI full={} expired={} accepted_before={} accepted_after={}",
             observed.full, observed.expired, observed.accepted[0], observed.accepted[1]);
    println!("EDGE_HOST_GAPS elapsed_ms={} hold_ms={held_ms} p99_us={p99} max_us={worst}",
             observed.elapsed.as_millis());
}
