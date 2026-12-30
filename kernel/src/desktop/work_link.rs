//! One private prompt, one trusted classifier, no desktop wait or shared file.
//! Both sides use the same monotonic millisecond epoch. Stopping a session
//! revokes unread work and delivery. It cannot retract a prompt that was
//! already handed to the classifier or prevent it retaining its own copy.
use super::{projection, Session, Step, Topic, WAIT};
use crate::{Result, Stop};
use aios_bus::m2::{LlmRequest, LlmResponse, NO_STOP_TOKEN, RESP_STATUS_ERROR};
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering::SeqCst};

// Frozen at publication. A later good health packet must not extend a
// prompt that is already on the worker. See work_controls::Controls::tick.
const HEALTH_MS: u64 = 1000;
const BAD: u8 = 255;
const TOPICS: [(Topic, &[u8]); 4] = [
    (Topic::Timing, b"timing"), (Topic::Energy, b"energy"),
    (Topic::Vision, b"vision"), (Topic::Network, b"network"),
];

// Only the desktop writes request, born, until and current. Only the worker
// writes reply and completed. Neither side waits for the other. A unique
// tag is published last and invalidated before the next request is written.
// The worker samples it on both sides of the copy. Sequential consistency
// plus the non-reusing tag excludes a mixture of two validated prompts.
struct Page {
    current: AtomicU64,
    born: AtomicU64,
    until: AtomicU64,
    request: [AtomicU8; LlmRequest::BYTES],
    reply: AtomicU8,
    completed: AtomicU64,
    finished: AtomicU64,
    closed: AtomicBool,
    gone: AtomicBool,
}

impl Page {
    fn cancel(&self) {
        self.current.store(0, SeqCst);
        for byte in &self.request { byte.store(0, SeqCst); }
    }
}

pub(crate) struct Controller(Arc<Page>);
pub(super) struct Pending {
    page: Arc<Page>,
    until: u64,
}
impl Drop for Pending {
    fn drop(&mut self) { self.page.cancel(); }
}
impl Drop for Controller {
    fn drop(&mut self) {
        self.0.cancel();
        self.0.closed.store(true, SeqCst);
    }
}

/// Move this endpoint to a trusted worker before doing any inference.
/// It cannot be cloned. It receives neither a grant nor a file handle.
pub struct Classifier {
    page: Arc<Page>,
    last: u64,
}

impl Drop for Classifier {
    fn drop(&mut self) { self.page.gone.store(true, SeqCst); }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Poll { Idle, Closed, Expired, Discarded, Malformed, Published }

fn encode(tag: u64, prompt: &[u8]) -> Option<[u8; LlmRequest::BYTES]> {
    let mut r = LlmRequest {
        req_id: tag, trace_id: tag.rotate_left(17), seq_id: 1, flags: 0,
        max_tokens: 1, stop_token: NO_STOP_TOKEN, prompt: [0; LlmRequest::PROMPT_BYTES],
    };
    r.set_prompt_text(prompt).ok()?;
    let mut out = [0; LlmRequest::BYTES];
    r.to_bytes(&mut out).ok()?;
    Some(out)
}

fn classify(r: &LlmRequest, value: Option<LlmResponse>) -> u8 {
    // Check the entire canonical M2 value, including spare payload bytes,
    // tags, counters, status and token fields. Never display a wire string.
    let expected = |n, label: &[u8]| LlmResponse::final_reply(
        r.req_id, r.trace_id, r.seq_id, n, 0, 0, 0, label).ok();
    let Some(got) = value else { return BAD; };
    for (i, (_, word)) in TOPICS.iter().enumerate() {
        if expected(1, word) == Some(got) { return i as u8 + 1; }
    }
    for message in [b"model unavailable".as_slice(), b"no classification".as_slice()] {
        if let Some(mut error) = expected(0, message) {
            error.status = RESP_STATUS_ERROR;
            if error == got { return 0; }
        }
    }
    BAD
}

impl Classifier {
    /// Call on the worker only. Read and run at most one still-current job.
    /// A long or failed callback does not own a lock needed by the desktop.
    pub fn poll(&mut self, mut now: impl FnMut() -> u64,
                run: impl FnOnce(&LlmRequest) -> Option<LlmResponse>) -> Poll {
        let p = &self.page;
        if p.closed.load(SeqCst) { return Poll::Closed; }
        let tag = p.current.load(SeqCst);
        if tag == 0 || tag == self.last { return Poll::Idle; }
        self.last = tag;
        let born = p.born.load(SeqCst);
        let until = p.until.load(SeqCst);
        let mut raw = [0; LlmRequest::BYTES];
        for (dst, src) in raw.iter_mut().zip(&p.request) { *dst = src.load(SeqCst); }
        let Some(request) = LlmRequest::from_bytes(&raw).ok() else { return Poll::Malformed; };
        let start = now();
        if p.current.load(SeqCst) != tag { return Poll::Discarded; }
        if start < born || start > until { return Poll::Expired; }
        if request.req_id != tag { return Poll::Malformed; }
        let code = classify(&request, run(&request));
        let end = now();
        if p.current.load(SeqCst) != tag { return Poll::Discarded; }
        if end < start || end > until { return Poll::Expired; }
        p.reply.store(code, SeqCst);
        p.finished.store(end, SeqCst);
        // Even a concurrent cancellation between this check and the store
        // can publish only the OLD tag. The owner no longer accepts that tag.
        p.completed.store(tag, SeqCst);
        if code == BAD { Poll::Malformed } else { Poll::Published }
    }

    #[cfg(runtime_test)]
    pub fn vacant(&self) -> bool {
        self.page.current.load(SeqCst) == 0 &&
            self.page.request.iter().all(|b| b.load(SeqCst) == 0)
    }
}

impl Session {
    #[cfg(owner_link)]
    pub(crate) fn reader_status(&mut self,previous:bool,report:Option<&[u8;48]>)
        ->Result<(bool,bool)> {
        let Some(endpoint)=&self.reader_link else {
            return if report.is_some(){Err(Stop::Integrity)}else{Ok((previous,false))};
        };
        let gone=endpoint.0.gone.load(SeqCst);
        if report.is_none() && (!gone ||
            !(self.desk.local() || self.desk.awaiting() || self.desk.metrics().is_some())) {
            return Ok((previous,false));
        }
        let old=(self.desk.local(),self.desk.awaiting(),self.desk.health());
        // A missing endpoint cannot be made ready by a queued good packet.
        let bytes=if gone{&[][..]}else{report.ok_or(Stop::Integrity)?.as_slice()};
        self.desk.refresh(self.last,bytes);
        let retired=self.lookup_tick();
        let changed=old!=(self.desk.local(),self.desk.awaiting(),self.desk.health());
        let paint=matches!(self.desk.focus(),Some(work_shell::App::Monitor|work_shell::App::Settings));
        Ok((previous||retired||changed,paint))
    }

    /// Bind before enabling local answers. Replacing a lost worker requires
    /// fresh consent with the old permission off and no live dialog.
    pub fn bind_reader(&mut self) -> Option<Classifier> {
        if self.stop.is_some() || self.frames == 0 || self.decision() ||
            self.desk.local() || self.desk.awaiting() ||
            self.reader_link.as_ref().is_some_and(|l| !l.0.gone.load(SeqCst)) {
            return None;
        }
        let page = Arc::new(Page {
            current: AtomicU64::new(0), born: AtomicU64::new(0), until: AtomicU64::new(0),
            request: core::array::from_fn(|_| AtomicU8::new(0)), reply: AtomicU8::new(BAD),
            completed: AtomicU64::new(0), finished: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            gone: AtomicBool::new(false),
        });
        self.reader_link = Some(Controller(Arc::clone(&page)));
        Some(Classifier { page, last: 0 })
    }

    // Called only on an idle turn, after all time, input and permit checks.
    // A key (especially Escape) has priority over a simultaneous answer.
    pub(crate) fn pump_reader(&mut self) -> Result<bool> {
        let Some(ctrl) = &self.reader_link else { return Ok(false); };
        let Some(panel) = &mut self.lookup else { return Ok(false); };
        let Step::Waiting { tag, at, taken } = &mut panel.step else { return Ok(false); };
        if panel.permit.is_none() { return Err(Stop::Integrity); }
        let p = &ctrl.0;
        if p.gone.load(SeqCst) {
            panel.refuse("Worker stopped. Press Esc to return to Notes.");
            return Ok(true);
        }
        if !*taken {
            if panel.pending.is_some() || p.current.load(SeqCst) != 0 { return Err(Stop::Integrity); }
            let stamp = self.desk.metrics().ok_or(Stop::Integrity)?.stamp_ms;
            let until = at.saturating_add(WAIT - 1).min(stamp.saturating_add(HEALTH_MS));
            let raw = encode(*tag, panel.prompt.as_bytes()).ok_or(Stop::Integrity)?;
            panel.pending = Some(Pending { page: Arc::clone(p), until });
            *taken = true;
            p.born.store(self.last, SeqCst);
            p.until.store(until, SeqCst);
            for (dst, b) in p.request.iter().zip(raw) { dst.store(b, SeqCst); }
            p.current.store(*tag, SeqCst);
            return Ok(false);
        }
        let lease = panel.pending.as_ref().ok_or(Stop::Integrity)?;
        if self.last > lease.until {
            panel.refuse("The request expired. Press Esc to return to Notes.");
            return Ok(true);
        }
        if p.completed.load(SeqCst) != *tag || p.finished.load(SeqCst) > self.last {
            return Ok(false);
        }
        let value = p.reply.load(SeqCst);
        panel.pending = None;
        let topic = match value {
            0 => None,
            1..=4 => Some(TOPICS[value as usize - 1].0),
            _ => {
                panel.refuse("Invalid reply. Press Esc to return to Notes.");
                return Ok(true);
            }
        };
        panel.resolve(&mut self.volume, projection(topic))?;
        Ok(true)
    }
}

#[cfg(test)]
mod checks {
    use super::*;

    #[test]
    fn every_bit_of_a_success_is_checked() {
        let raw = encode(31,b"wake").unwrap();
        let q = LlmRequest::from_bytes(&raw).unwrap();
        let mut flips = 0;
        for (i,(_,label)) in TOPICS.iter().enumerate() {
            let r = LlmResponse::final_reply(q.req_id,q.trace_id,1,1,0,0,0,label).unwrap();
            assert_eq!(classify(&q,Some(r)),i as u8+1);
            let mut bytes = [0;LlmResponse::BYTES];
            r.to_bytes(&mut bytes).unwrap();
            for k in 0..bytes.len() {
                for bit in 0..8 {
                    bytes[k] ^= 1<<bit;
                    assert_eq!(classify(&q,LlmResponse::from_bytes(&bytes).ok()),BAD);
                    bytes[k] ^= 1<<bit;
                    flips+=1;
                }
            }
        }
        assert_eq!(flips,7168);
    }

    #[test]
    fn strict_error_and_request_shapes() {
        let raw = encode(u64::MAX-1, &[b'c';56]).unwrap();
        let q = LlmRequest::from_bytes(&raw).unwrap();
        assert_eq!(q.req_id,u64::MAX-1);
        assert_eq!(q.trace_id,(u64::MAX-1).rotate_left(17));
        assert_eq!(q.max_tokens,1);
        assert_eq!(q.prompt_text(),&[b'c';56]);
        assert_eq!(&q.prompt[56..],&[0;136]);
        assert_eq!(classify(&q,None),BAD);
        for label in [b"model unavailable".as_slice(),b"no classification".as_slice()] {
            let mut r = LlmResponse::final_reply(q.req_id,q.trace_id,1,0,0,0,0,label).unwrap();
            assert_eq!(classify(&q,Some(r)),BAD);
            r.status=RESP_STATUS_ERROR;
            assert_eq!(classify(&q,Some(r)),0);
            r.text[159]=1;
            assert_eq!(classify(&q,Some(r)),BAD);
        }
    }

    #[test]
    fn fixed_storage_send_and_deadline() {
        fn must_send<T:Send>() {}
        must_send::<Classifier>();
        assert!(core::mem::size_of::<Page>()<=320);
        assert!(core::mem::size_of::<Classifier>()<=24);
        assert_eq!(WAIT,750);
        assert_eq!(HEALTH_MS,1000);
    }
}
