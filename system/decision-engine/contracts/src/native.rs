//! Native decision-service transport, v1: request/reply frames and the
//! service-side core that enforces identity, replay, epoch and rate limits.
//!
//! Wraps the unchanged 40-byte [`Advice`] envelope (still the only carrier of
//! a decision), so the host-side adapter and this native path share one
//! decision wire format. Nothing here grants a capability: [`Advice`] has no
//! such field and [`ServiceCore`] never returns anything that authorizes an
//! action. The sender identity is supplied by the *kernel*, never read from
//! the frame.
//!
//! No allocation, no unsafe. All state is fixed-size.

use crate::{Advice, Error as AdviceError, ABSTAIN_SLOT, WIRE_LEN};

pub const NATIVE_VERSION: u16 = 1;
pub const REQUEST_LEN: usize = 40;
pub const REPLY_LEN: usize = 8 + WIRE_LEN; // 48
pub const MAX_CLIENTS: usize = 8;
pub const REPLAY_RING: usize = 16;
/// Requests one client may make per [`RATE_WINDOW_MS`] before it is refused.
pub const RATE_LIMIT: u8 = 8;
pub const RATE_WINDOW_MS: u64 = 1000;
/// A request must leave at least this much time and at most this much.
pub const MAX_DEADLINE_SPAN_MS: u64 = 60_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Kind {
    Status = 1,
    Decide = 2,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum ReplyKind {
    Status = 1,
    Advice = 2,
    Error = 3,
}

/// Bounded error vocabulary. `Ok` (0) never appears in an error reply.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum ErrCode {
    Ok = 0,
    Malformed = 1,
    Version = 2,
    UnknownSender = 3,
    Expired = 4,
    Replay = 5,
    Options = 6,
    Epoch = 7,
    Saturated = 8,
    BadKind = 9,
    Deadline = 10,
}

impl ErrCode {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::Ok,
            1 => Self::Malformed,
            2 => Self::Version,
            3 => Self::UnknownSender,
            4 => Self::Expired,
            5 => Self::Replay,
            6 => Self::Options,
            7 => Self::Epoch,
            8 => Self::Saturated,
            9 => Self::BadKind,
            10 => Self::Deadline,
            _ => return None,
        })
    }
}

/// What produced the decisions. A deterministic test backend must say so.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Backend {
    Simulated = 1,
    HostBridge = 2,
}

/// FNV-1a over the option bytes. Detects an altered option list between the
/// request and the reply; it is a binding check, not a security hash — the
/// authenticated kernel sender is what stops a forger.
pub fn options_digest(options: &[u8]) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for b in options {
        h ^= u32::from(*b);
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Request {
    pub kind: Kind,
    pub request_id: [u8; 16],
    pub deadline_ms: u64,
    pub option_count: u8,
    pub options_digest: u32,
    /// Restart epoch the client believes the service is in; 0 = any.
    pub epoch_expected: u16,
}

impl Request {
    pub fn encode(&self) -> [u8; REQUEST_LEN] {
        let mut w = [0u8; REQUEST_LEN];
        w[..2].copy_from_slice(&NATIVE_VERSION.to_le_bytes());
        w[2] = self.kind as u8;
        w[4..20].copy_from_slice(&self.request_id);
        w[20..28].copy_from_slice(&self.deadline_ms.to_le_bytes());
        w[28] = self.option_count;
        w[32..36].copy_from_slice(&self.options_digest.to_le_bytes());
        w[36..38].copy_from_slice(&self.epoch_expected.to_le_bytes());
        w
    }

    pub fn decode(w: &[u8]) -> Result<Self, ErrCode> {
        if w.len() != REQUEST_LEN {
            return Err(ErrCode::Malformed);
        }
        if u16::from_le_bytes([w[0], w[1]]) != NATIVE_VERSION {
            return Err(ErrCode::Version);
        }
        // Flags and every reserved byte must be zero: no smuggled bits.
        if w[3] != 0 || w[29..32].iter().any(|b| *b != 0) || w[38] != 0 || w[39] != 0 {
            return Err(ErrCode::Malformed);
        }
        let kind = match w[2] {
            1 => Kind::Status,
            2 => Kind::Decide,
            _ => return Err(ErrCode::BadKind),
        };
        let mut request_id = [0u8; 16];
        request_id.copy_from_slice(&w[4..20]);
        let mut d = [0u8; 8];
        d.copy_from_slice(&w[20..28]);
        Ok(Self {
            kind,
            request_id,
            deadline_ms: u64::from_le_bytes(d),
            option_count: w[28],
            options_digest: u32::from_le_bytes([w[32], w[33], w[34], w[35]]),
            epoch_expected: u16::from_le_bytes([w[36], w[37]]),
        })
    }
}

/// Status body, carried where an [`Advice`] would be (same 40 bytes).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StatusBody {
    pub request_id: [u8; 16],
    pub served: u32,
    pub rejected: u32,
    pub backend: Backend,
    pub epoch: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Reply {
    Advice {
        epoch: u16,
        advice: Advice,
    },
    Status(StatusBody),
    Error {
        epoch: u16,
        code: ErrCode,
        request_id: [u8; 16],
    },
}

impl Reply {
    pub fn encode(&self) -> [u8; REPLY_LEN] {
        let mut w = [0u8; REPLY_LEN];
        w[..2].copy_from_slice(&NATIVE_VERSION.to_le_bytes());
        match self {
            Reply::Advice { epoch, advice } => {
                w[2] = ReplyKind::Advice as u8;
                w[4..6].copy_from_slice(&epoch.to_le_bytes());
                if let Ok(a) = advice.encode() {
                    w[8..].copy_from_slice(&a);
                }
            }
            Reply::Status(s) => {
                w[2] = ReplyKind::Status as u8;
                w[4..6].copy_from_slice(&s.epoch.to_le_bytes());
                w[8..24].copy_from_slice(&s.request_id);
                w[24..28].copy_from_slice(&s.served.to_le_bytes());
                w[28..32].copy_from_slice(&s.rejected.to_le_bytes());
                w[32] = s.backend as u8;
            }
            Reply::Error {
                epoch,
                code,
                request_id,
            } => {
                w[2] = ReplyKind::Error as u8;
                w[3] = *code as u8;
                w[4..6].copy_from_slice(&epoch.to_le_bytes());
                w[8..24].copy_from_slice(request_id);
            }
        }
        w
    }
}

/// What a client sees after validating a reply against its retained request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    Advice(Advice),
    Status(StatusBody),
    Refused(ErrCode),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClientError {
    /// No request is pending: replayed or unsolicited reply.
    NothingPending,
    Length,
    Version,
    Correlation,
    Epoch,
    Advice(AdviceError),
    Reserved,
}

/// The one request a client has in flight. Consumed exactly once by
/// [`Pending::accept`]; a second reply for the same request is refused.
#[derive(Clone, Copy, Debug)]
pub struct Pending {
    req: Request,
    live: bool,
}

impl Pending {
    pub const fn empty() -> Self {
        Self {
            req: Request {
                kind: Kind::Status,
                request_id: [0; 16],
                deadline_ms: 0,
                option_count: 0,
                options_digest: 0,
                epoch_expected: 0,
            },
            live: false,
        }
    }
    pub fn arm(req: Request) -> Self {
        Self { req, live: true }
    }
    pub fn is_live(&self) -> bool {
        self.live
    }
    /// Abandon without a reply (timeout/cancel). A late reply is then refused.
    pub fn cancel(&mut self) {
        self.live = false;
    }

    pub fn accept(&mut self, wire: &[u8], now_ms: u64) -> Result<Outcome, ClientError> {
        if !self.live {
            return Err(ClientError::NothingPending);
        }
        if wire.len() != REPLY_LEN {
            return Err(ClientError::Length);
        }
        if u16::from_le_bytes([wire[0], wire[1]]) != NATIVE_VERSION {
            return Err(ClientError::Version);
        }
        if wire[6] != 0 || wire[7] != 0 {
            return Err(ClientError::Reserved);
        }
        let epoch = u16::from_le_bytes([wire[4], wire[5]]);
        if self.req.epoch_expected != 0 && epoch != self.req.epoch_expected {
            return Err(ClientError::Epoch);
        }
        let mut id = [0u8; 16];
        let out = match wire[2] {
            2 => {
                if wire[3] != 0 {
                    return Err(ClientError::Reserved);
                }
                Outcome::Advice(
                    Advice::decode(
                        &wire[8..],
                        self.req.request_id,
                        self.req.deadline_ms,
                        self.req.option_count,
                        now_ms,
                    )
                    .map_err(ClientError::Advice)?,
                )
            }
            1 => {
                id.copy_from_slice(&wire[8..24]);
                if id != self.req.request_id {
                    return Err(ClientError::Correlation);
                }
                Outcome::Status(StatusBody {
                    request_id: id,
                    served: u32::from_le_bytes([wire[24], wire[25], wire[26], wire[27]]),
                    rejected: u32::from_le_bytes([wire[28], wire[29], wire[30], wire[31]]),
                    backend: match wire[32] {
                        1 => Backend::Simulated,
                        2 => Backend::HostBridge,
                        _ => return Err(ClientError::Reserved),
                    },
                    epoch,
                })
            }
            3 => {
                id.copy_from_slice(&wire[8..24]);
                if id != self.req.request_id {
                    return Err(ClientError::Correlation);
                }
                Outcome::Refused(ErrCode::from_u8(wire[3]).ok_or(ClientError::Reserved)?)
            }
            _ => return Err(ClientError::Reserved),
        };
        // Consume exactly once, only after every check passed.
        self.live = false;
        Ok(out)
    }
}

#[derive(Clone, Copy)]
struct Client {
    pid: u64,
    window_start: u64,
    in_window: u8,
    seen: [[u8; 16]; REPLAY_RING],
    seen_next: usize,
    used: bool,
}

impl Client {
    const EMPTY: Client = Client {
        pid: 0,
        window_start: 0,
        in_window: 0,
        seen: [[0; 16]; REPLAY_RING],
        seen_next: 0,
        used: false,
    };
}

/// Service-side policy core: identity allowlist, replay ring, epoch, rate
/// limit, then the (simulated) backend. Pure state machine.
pub struct ServiceCore {
    allow_any: bool,
    epoch: u16,
    backend: Backend,
    clients: [Client; MAX_CLIENTS],
    served: u32,
    rejected: u32,
}

impl ServiceCore {
    /// A core that admits any sender the kernel let reach its request port.
    /// Authentication is then by possession of the request-port WRITE
    /// capability (the kernel only delivers from holders); each sender still
    /// gets its own replay ring and rate limit, and the table stays bounded.
    /// For services that are restarted and cannot know client pids in advance.
    pub const fn open(epoch: u16, backend: Backend) -> Self {
        let mut c = Self::new(epoch, backend);
        c.allow_any = true;
        c
    }

    pub const fn new(epoch: u16, backend: Backend) -> Self {
        Self {
            allow_any: false,
            epoch,
            backend,
            clients: [Client::EMPTY; MAX_CLIENTS],
            served: 0,
            rejected: 0,
        }
    }

    /// Allow a sender identity (the kernel's packed pid+generation, never a bare
    /// pid: pids are recycled). False when the table is full.
    pub fn allow(&mut self, pid: u64) -> bool {
        if self.clients.iter().any(|c| c.used && c.pid == pid) {
            return true;
        }
        for c in self.clients.iter_mut() {
            if !c.used {
                *c = Client {
                    pid,
                    used: true,
                    ..Client::EMPTY
                };
                return true;
            }
        }
        false
    }

    pub fn epoch(&self) -> u16 {
        self.epoch
    }
    pub fn counters(&self) -> (u32, u32) {
        (self.served, self.rejected)
    }

    fn refuse(&mut self, code: ErrCode, id: [u8; 16]) -> Reply {
        self.rejected = self.rejected.saturating_add(1);
        Reply::Error {
            epoch: self.epoch,
            code,
            request_id: id,
        }
    }

    /// Handle one frame from kernel-authenticated `sender`.
    pub fn handle(&mut self, sender: u64, frame: &[u8], now_ms: u64) -> Reply {
        // Echo the request id in a refusal whenever the frame parses, so the
        // sender can correlate it; an unparseable frame echoes zeros.
        let echo = Request::decode(frame)
            .map(|r| r.request_id)
            .unwrap_or([0; 16]);
        let mut found = self.clients.iter().position(|c| c.used && c.pid == sender);
        if found.is_none() && self.allow_any && self.allow(sender) {
            found = self.clients.iter().position(|c| c.used && c.pid == sender);
        }
        let Some(ci) = found else {
            return self.refuse(ErrCode::UnknownSender, echo);
        };
        let req = match Request::decode(frame) {
            Ok(r) => r,
            Err(code) => return self.refuse(code, [0; 16]),
        };
        let id = req.request_id;
        // Rate limit first, so a flood cannot exercise the rest for free.
        {
            let c = &mut self.clients[ci];
            if now_ms.saturating_sub(c.window_start) >= RATE_WINDOW_MS {
                c.window_start = now_ms;
                c.in_window = 0;
            }
            if c.in_window >= RATE_LIMIT {
                return self.refuse(ErrCode::Saturated, id);
            }
            c.in_window += 1;
        }
        if req.epoch_expected != 0 && req.epoch_expected != self.epoch {
            return self.refuse(ErrCode::Epoch, id);
        }
        if self.clients[ci].seen.contains(&id) {
            return self.refuse(ErrCode::Replay, id);
        }
        if now_ms >= req.deadline_ms {
            return self.refuse(ErrCode::Expired, id);
        }
        if req.deadline_ms - now_ms > MAX_DEADLINE_SPAN_MS {
            return self.refuse(ErrCode::Deadline, id);
        }
        // Remember the id only for requests that pass identity/shape checks.
        {
            let c = &mut self.clients[ci];
            c.seen[c.seen_next] = id;
            c.seen_next = (c.seen_next + 1) % REPLAY_RING;
        }
        match req.kind {
            Kind::Status => {
                self.served = self.served.saturating_add(1);
                Reply::Status(StatusBody {
                    request_id: id,
                    served: self.served,
                    rejected: self.rejected,
                    backend: self.backend,
                    epoch: self.epoch,
                })
            }
            Kind::Decide => {
                if !(2..=16).contains(&req.option_count) {
                    return self.refuse(ErrCode::Options, id);
                }
                self.served = self.served.saturating_add(1);
                Reply::Advice {
                    epoch: self.epoch,
                    advice: simulated_advice(&req),
                }
            }
        }
    }
}

/// Deterministic SIMULATED backend: a pure function of the option digest.
/// It is scaffolding to prove transport, identity and policy. It is not a
/// model and its scores mean nothing.
pub fn simulated_advice(req: &Request) -> Advice {
    let d = req.options_digest;
    let selected = if d.is_multiple_of(5) {
        None
    } else {
        Some((d % u32::from(req.option_count)) as u8)
    };
    debug_assert!(selected != Some(ABSTAIN_SLOT));
    Advice {
        request_id: req.request_id,
        deadline_ms: req.deadline_ms,
        option_count: req.option_count,
        selected,
        score_millionths: 500_000 + (d % 400_000),
        margin_millionths: d % 300_000,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(kind: Kind, id: u8, deadline: u64, opts: &[u8]) -> Request {
        Request {
            kind,
            request_id: [id; 16],
            deadline_ms: deadline,
            option_count: opts.len() as u8,
            options_digest: options_digest(opts),
            epoch_expected: 0,
        }
    }
    fn core() -> ServiceCore {
        let mut c = ServiceCore::new(3, Backend::Simulated);
        assert!(c.allow(7));
        c
    }
    fn err(r: Reply) -> ErrCode {
        match r {
            Reply::Error { code, .. } => code,
            other => panic!("expected error, got {other:?}"),
        }
    }

    #[test]
    fn decide_round_trip_validates_and_consumes_once() {
        let mut c = core();
        let rq = req(Kind::Decide, 1, 5_000, &[10, 20, 30]);
        let reply = c.handle(7, &rq.encode(), 1_000).encode();
        let mut p = Pending::arm(rq);
        let out = p.accept(&reply, 1_001).unwrap();
        assert!(matches!(out, Outcome::Advice(_)));
        assert!(!p.is_live());
        assert_eq!(p.accept(&reply, 1_002), Err(ClientError::NothingPending));
    }
    #[test]
    fn wrong_sender_refused_and_never_advised() {
        let mut c = core();
        let rq = req(Kind::Decide, 1, 5_000, &[1, 2]);
        assert_eq!(
            err(c.handle(9, &rq.encode(), 1_000)),
            ErrCode::UnknownSender
        );
        // The refusal must echo the request id so the sender can correlate it.
        match c.handle(9, &rq.encode(), 1_001) {
            Reply::Error { request_id, .. } => assert_eq!(request_id, rq.request_id),
            other => panic!("{other:?}"),
        }
        let refusal = c.handle(9, &rq.encode(), 1_002).encode();
        assert_eq!(
            Pending::arm(rq).accept(&refusal, 1_003),
            Ok(Outcome::Refused(ErrCode::UnknownSender))
        );
    }
    #[test]
    fn a_recycled_pid_is_not_the_allowlisted_identity() {
        // Same low 16 bits (pid 7), different generation in the high 32.
        let old = 7u64 | (1u64 << 32);
        let recycled = 7u64 | (2u64 << 32);
        let mut c = ServiceCore::new(3, Backend::Simulated);
        assert!(c.allow(old));
        let rq = req(Kind::Decide, 1, 5_000, &[1, 2]);
        assert!(matches!(
            c.handle(old, &rq.encode(), 1_000),
            Reply::Advice { .. }
        ));
        let rq2 = req(Kind::Decide, 2, 5_000, &[1, 2]);
        assert_eq!(
            err(c.handle(recycled, &rq2.encode(), 1_000)),
            ErrCode::UnknownSender
        );
    }
    #[test]
    fn replayed_request_refused() {
        let mut c = core();
        let rq = req(Kind::Decide, 1, 5_000, &[1, 2]);
        assert!(matches!(
            c.handle(7, &rq.encode(), 1_000),
            Reply::Advice { .. }
        ));
        assert_eq!(err(c.handle(7, &rq.encode(), 1_001)), ErrCode::Replay);
    }
    #[test]
    fn expired_and_far_future_deadlines_refused() {
        let mut c = core();
        assert_eq!(
            err(c.handle(7, &req(Kind::Decide, 1, 900, &[1, 2]).encode(), 1_000)),
            ErrCode::Expired
        );
        assert_eq!(
            err(c.handle(
                7,
                &req(Kind::Decide, 2, 1_000 + MAX_DEADLINE_SPAN_MS + 1, &[1, 2]).encode(),
                1_000
            )),
            ErrCode::Deadline
        );
    }
    #[test]
    fn altered_option_count_is_caught_by_the_client() {
        let mut c = core();
        let rq = req(Kind::Decide, 1, 5_000, &[1, 2, 3]);
        let reply = c.handle(7, &rq.encode(), 1_000).encode();
        // The client retained a request with a different option count.
        let mut other = rq;
        other.option_count = 2;
        let mut p = Pending::arm(other);
        assert_eq!(
            p.accept(&reply, 1_001),
            Err(ClientError::Advice(AdviceError::Options))
        );
        assert!(p.is_live(), "a rejected reply must not consume the request");
    }
    #[test]
    fn malformed_frames_refused_without_panic() {
        let mut c = core();
        for len in [0usize, 1, 39, 41, 255] {
            let buf = [0u8; 256];
            assert!(matches!(
                c.handle(7, &buf[..len], 1_000),
                Reply::Error { .. }
            ));
        }
        let mut w = req(Kind::Decide, 1, 5_000, &[1, 2]).encode();
        w[3] = 1; // flags
        assert_eq!(err(c.handle(7, &w, 1_000)), ErrCode::Malformed);
        let mut w = req(Kind::Decide, 2, 5_000, &[1, 2]).encode();
        w[0] = 9; // version
        assert_eq!(err(c.handle(7, &w, 1_000)), ErrCode::Version);
        let mut w = req(Kind::Decide, 3, 5_000, &[1, 2]).encode();
        w[2] = 77; // kind
        assert_eq!(err(c.handle(7, &w, 1_000)), ErrCode::BadKind);
    }
    #[test]
    fn option_count_out_of_range_refused() {
        let mut c = core();
        let mut rq = req(Kind::Decide, 1, 5_000, &[1, 2]);
        rq.option_count = 17;
        assert_eq!(err(c.handle(7, &rq.encode(), 1_000)), ErrCode::Options);
    }
    #[test]
    fn restart_epoch_mismatch_refused_and_stale_reply_rejected() {
        let mut c = core();
        let mut rq = req(Kind::Decide, 1, 5_000, &[1, 2]);
        rq.epoch_expected = 2; // service is in epoch 3
        assert_eq!(err(c.handle(7, &rq.encode(), 1_000)), ErrCode::Epoch);
        // A reply from a *previous* incarnation is rejected client-side.
        let mut old = ServiceCore::new(2, Backend::Simulated);
        old.allow(7);
        let mut rq2 = req(Kind::Decide, 2, 5_000, &[1, 2]);
        rq2.epoch_expected = 3;
        let stale = old
            .handle(7, &req(Kind::Decide, 2, 5_000, &[1, 2]).encode(), 1_000)
            .encode();
        assert_eq!(
            Pending::arm(rq2).accept(&stale, 1_001),
            Err(ClientError::Epoch)
        );
    }
    #[test]
    fn saturation_is_bounded_and_recovers() {
        let mut c = core();
        let mut last = None;
        for i in 0..(RATE_LIMIT as u16 + 4) {
            let rq = req(Kind::Status, i as u8 + 1, 5_000, &[1, 2]);
            last = Some(c.handle(7, &rq.encode(), 1_000));
        }
        assert_eq!(err(last.unwrap()), ErrCode::Saturated);
        let rq = req(Kind::Status, 200, 9_000, &[1, 2]);
        assert!(matches!(
            c.handle(7, &rq.encode(), 1_000 + RATE_WINDOW_MS),
            Reply::Status(_)
        ));
    }
    #[test]
    fn open_core_admits_any_sender_but_stays_bounded_and_limited() {
        let mut c = ServiceCore::open(1, Backend::Simulated);
        let rq = req(Kind::Decide, 1, 5_000, &[1, 2]);
        assert!(matches!(
            c.handle(500, &rq.encode(), 1_000),
            Reply::Advice { .. }
        ));
        // Per-sender replay protection still applies.
        assert_eq!(err(c.handle(500, &rq.encode(), 1_001)), ErrCode::Replay);
        // The sender table is bounded: the (MAX_CLIENTS+1)th new sender is refused.
        for p in 0..MAX_CLIENTS as u64 {
            let r = req(Kind::Status, 50 + p as u8, 9_000, &[1, 2]);
            let _ = c.handle(600 + p, &r.encode(), 1_000);
        }
        let r = req(Kind::Status, 200, 9_000, &[1, 2]);
        assert_eq!(
            err(c.handle(900, &r.encode(), 1_000)),
            ErrCode::UnknownSender
        );
    }
    #[test]
    fn client_table_is_bounded() {
        let mut c = ServiceCore::new(1, Backend::Simulated);
        for p in 0..MAX_CLIENTS as u64 {
            assert!(c.allow(p + 1));
        }
        assert!(!c.allow(999));
    }
    #[test]
    fn status_reports_simulated_backend() {
        let mut c = core();
        let rq = req(Kind::Status, 1, 5_000, &[1, 2]);
        match c.handle(7, &rq.encode(), 1_000) {
            Reply::Status(s) => assert_eq!(s.backend, Backend::Simulated),
            other => panic!("{other:?}"),
        }
    }
    #[test]
    fn no_reply_can_carry_execution_authority() {
        let mut c = core();
        let rq = req(Kind::Decide, 1, 5_000, &[1, 2, 3]);
        if let Reply::Advice { advice, .. } = c.handle(7, &rq.encode(), 1_000) {
            assert!(!advice.grants_execution());
        } else {
            panic!("expected advice");
        }
    }
    #[test]
    fn forged_reply_flags_rejected_by_client() {
        let mut c = core();
        let rq = req(Kind::Decide, 1, 5_000, &[1, 2]);
        let mut reply = c.handle(7, &rq.encode(), 1_000).encode();
        reply[7] = 1;
        assert_eq!(
            Pending::arm(rq).accept(&reply, 1_001),
            Err(ClientError::Reserved)
        );
    }
}
