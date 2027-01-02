//! Hour-only wake fallback. One controller, one release grid, no blocking
//! lock acquisition during the mission. Only the elected writer can issue.
use super::*;
use std::sync::{Mutex, TryLockError};

const _: () = assert!(cfg!(all(motion_peer, motion_hour, servo_complete)));
const DELAY_NS: [u64; 3] = [0, 60_000, 120_000];

// Zero-based releases lost on job 164854822428. Deny the primary on
// both intervals and the first helper on the second interval.
fn eligible(slot: u64, lane: usize, lag: u64) -> bool {
    lag >= DELAY_NS[lane]
        && !(lane == 0 && (736_983..=736_987).contains(&slot))
        && !(lane < 2 && (2_616_287..=2_616_288).contains(&slot))
}

struct State {
    ctrl: Controller,
    next: u64,
    used: usize,
    trace: Vec<[u64; 19]>,
    reports: Vec<[u64; 7]>,
    owners: Vec<[u64; 1]>,
}

pub(super) struct Relay<'a> {
    clock: &'a Clock,
    topic: &'a ResultPage,
    view: &'a ResultPage,
    camera: &'a Camera,
    page: &'a slide_page::Report,
    history: &'a slide_page::History,
    hint: AtomicU64,
    state: Mutex<State>,
}

impl<'a> Relay<'a> {
    pub(super) fn new(clock: &'a Clock, topic: &'a ResultPage, view: &'a ResultPage,
                      camera: &'a Camera, journal: (&'a slide_page::Report, &'a slide_page::History),
                      trace: Vec<[u64; 19]>, reports: Vec<[u64; 7]>) -> Self {
        assert_eq!((trace.len(), reports.len()), (WINDOWS, WINDOWS));
        let state = State {
            ctrl: Controller::new(0), next: 0, used: 0, trace, reports,
            owners: ready_rows(WINDOWS),
        };
        Self { clock, topic, view, camera, page: journal.0, history: journal.1,
               hint: AtomicU64::new(0), state: Mutex::new(state) }
    }

    // Called before releasing the start barrier's epoch, never while live.
    pub(super) fn arm(&self, start: u64) {
        let mut s = self.state.try_lock().unwrap();
        s.ctrl = Controller::new(start);
        s.next = start;
        self.hint.store(start, Ordering::Release);
    }

    #[inline]
    pub(super) fn poll(&self, start: u64, now: u64, lane: usize, model: &motion_peer::Pair<'_>) {
        let due = self.hint.load(Ordering::Acquire);
        if now < due || now >= start + DURATION { return; }
        let slot = (due - start) / PERIOD_NS;
        if !eligible(slot, lane, now-due) { return; }
        let mut guard = match self.state.try_lock() {
            Ok(locked) => locked,
            Err(TryLockError::WouldBlock) => return,
            Err(TryLockError::Poisoned(_)) => panic!("controller state poisoned"),
        };
        // An old poll can arrive after another writer committed. Never
        // transfer eligibility to a new release, even on the same CPU.
        let s = &mut *guard;
        if s.next != due { return; }
        let wake = self.clock.now();
        if wake >= start + DURATION { return; }
        let edge = Release::at(due, wake).unwrap();
        let n = s.used;
        let sample = self.view.read();
        let proposal = model.read(n);
        let decide = self.clock.now();
        s.ctrl.issue(edge, decide, sample, proposal, self.camera, self.topic).unwrap();
        let sent = self.clock.now();
        s.reports[n] = confirm(&mut s.ctrl, self.topic, sent, decide, self.page, self.history);
        let done = self.clock.now();
        let data = &s.ctrl.rail.data;
        let actual = self.topic.read().and_then(observation).unwrap();
        assert_eq!(actual, (data[0], decide, data[2], data[3] as i64));
        let v = s.ctrl.gate.latest();
        s.trace[n] = [due,wake,decide,done,edge.skipped,data[0],data[2],data[3],data[5],
                      data[6],data[7],data[8],data[9],v.id.seq,v.id.ns,v.pred.label,
                      s.ctrl.gate.cap,s.ctrl.gate.reason,data[4]];
        s.owners[n] = [lane as u64];
        s.used += 1;
        s.next = edge.next_ns;
        self.hint.store(s.next, Ordering::Release);
    }

    pub(super) fn lead(&self, start: u64, model: &motion_peer::Pair<'_>) {
        let end = start + DURATION;
        while self.hint.load(Ordering::Acquire) < end {
            let now = self.clock.now();
            if now >= end { break; }
            self.poll(start, now, 0, model);
            std::hint::spin_loop();
        }
    }

    // Both peers have joined. Keep an independent, immutable ownership row
    // for every real readback. Missing and late releases stay in the audit.
    pub(super) fn finish(&self) -> (Vec<[u64; 19]>, Vec<[u64; 7]>) {
        let mut guard = self.state.try_lock().unwrap();
        let s = &mut *guard;
        let mut counts = [0usize; 3];
        for row in &s.owners[..s.used] { counts[row[0] as usize] += 1; }
        save("servo-owners.bin", &s.owners[..s.used]);
        println!("PEER_RELAY commands={} lead={} first={} second={}",
            s.used, counts[0], counts[1], counts[2]);
        s.trace.truncate(s.used);
        s.reports.truncate(s.used);
        (std::mem::take(&mut s.trace), std::mem::take(&mut s.reports))
    }
}

pub(super) fn checks() {
    for (lane, guard) in [(1, 60_000), (2, 120_000)] {
        assert!(!eligible(10, lane, guard-1));
        assert!(eligible(10, lane, guard));
    }
    assert!(eligible(736_982, 0, 0) && eligible(736_988, 0, 0));
    assert!(eligible(2_616_286, 0, 0) && eligible(2_616_289, 0, 0));
    for slot in 736_983..=736_987 {
        assert!(!eligible(slot, 0, PERIOD_NS));
        assert!(eligible(slot, 1, 60_000));
    }
    for slot in 2_616_287..=2_616_288 {
        assert!(!eligible(slot, 0, PERIOD_NS) && !eligible(slot, 1, PERIOD_NS));
        assert!(eligible(slot, 2, 120_000));
    }
    println!("PEER_RELAY_TESTS start_guard=true forced=7 second_required=2");
}
