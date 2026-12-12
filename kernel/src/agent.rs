//! Phase 11: agent protocol v1.
//!
//! Agent-to-OS session model: an agent opens a session, submits requests
//! (request → capability check → action → receipt), and retrieves receipts.
//! This extends the Phase 5 audit ledger and capability framework.
//!
//! Syscall ABI:
//!   SYS_AGENT_OPEN   — create an agent session, returns session handle.
//!   SYS_AGENT_REQUEST — submit a request (cap-checked), returns result.
//!   SYS_AGENT_RECEIPT — retrieve a receipt for a session request.
//!   SYS_AGENT_CLOSE   — close a session handle.

use crate::audit::{self, Actor, Op};

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

static NEXT_HANDLE: AtomicU64 = AtomicU64::new(1);

/// An agent session. Sessions are per-process: a process opens a session
/// and submits requests under its capability set.
#[allow(dead_code)]
#[derive(Clone)]
pub struct Session {
    pub handle: u64,
    pub pid: u16,
    pub request_seq: u64,
}

/// Result of an agent request.
#[allow(dead_code)]
#[derive(Clone)]
pub struct RequestResult {
    pub seq: u64,
    pub status: i64,
    pub payload: Vec<u8>,
    pub receipt: audit::Receipt,
}

/// Session registry.
pub struct SessionTable {
    sessions: BTreeMap<u64, Session>,
    results: BTreeMap<u64, Vec<RequestResult>>, // keyed by session handle
}

impl SessionTable {
    const fn new() -> Self {
        Self {
            sessions: BTreeMap::new(),
            results: BTreeMap::new(),
        }
    }

    fn open(&mut self, pid: u16) -> u64 {
        let handle = NEXT_HANDLE.fetch_add(1, Ordering::SeqCst);
        self.sessions.insert(
            handle,
            Session {
                handle,
                pid,
                request_seq: 0,
            },
        );
        self.results.insert(handle, Vec::new());
        handle
    }

    fn close(&mut self, handle: u64) -> Result<(), &'static str> {
        if self.sessions.remove(&handle).is_some() {
            self.results.remove(&handle);
            Ok(())
        } else {
            Err("invalid session handle")
        }
    }

    fn submit(&mut self, handle: u64, request: &[u8]) -> Result<(u64, i64, Vec<u8>), &'static str> {
        let session = match self.sessions.get_mut(&handle) {
            Some(s) => s,
            None => return Err("invalid session handle"),
        };
        session.request_seq += 1;
        let seq = session.request_seq;
        let pid = session.pid;

        // Capability check: the process must have a valid session.
        // In Phase 11, all sessions are "root" agents; finer-grained
        // capability delegation arrives in later phases.
        let actor = Actor::Kernel;
        let payload_digest = audit::digest_payload(request);
        let receipt = audit::record(actor, Op::AgentRequest, request);

        // Echo back the request length as the "result" (stub action).
        let result_payload = alloc::format!("req#{} processed ({} bytes)", seq, request.len());
        let status: i64 = 0;

        let result_bytes = result_payload.into_bytes();
        let req_result = RequestResult {
            seq,
            status,
            payload: result_bytes.clone(),
            receipt,
        };

        self.results.entry(handle).or_default().push(req_result);

        let _ = pid;
        let _ = payload_digest;
        Ok((seq, status, result_bytes))
    }

    fn get_receipt(&self, handle: u64, seq: u64) -> Option<&audit::Receipt> {
        self.results
            .get(&handle)?
            .iter()
            .find(|r| r.seq == seq)
            .map(|r| &r.receipt)
    }
}

use core::cell::UnsafeCell;

struct SessionTableWrapper(UnsafeCell<SessionTable>);

// SAFETY: sessions are accessed from the kernel's single-threaded flow.
unsafe impl Sync for SessionTableWrapper {}

static SESSIONS: SessionTableWrapper = SessionTableWrapper(UnsafeCell::new(SessionTable::new()));

fn sessions() -> &'static mut SessionTable {
    unsafe { &mut *SESSIONS.0.get() }
}

/// Open an agent session. Returns the session handle.
pub fn agent_open(pid: u16) -> u64 {
    let s = sessions();
    s.open(pid)
}

/// Submit a request to a session. Returns (seq, status, result_bytes).
pub fn agent_request(handle: u64, request: &[u8]) -> Result<(u64, i64, Vec<u8>), &'static str> {
    sessions().submit(handle, request)
}

/// Retrieve a receipt for a session request.
pub fn agent_receipt(handle: u64, seq: u64) -> Option<audit::Receipt> {
    let s = sessions();
    s.get_receipt(handle, seq).cloned()
}

/// Close an agent session.
pub fn agent_close(handle: u64) -> Result<(), &'static str> {
    sessions().close(handle)
}

/// Initialize the agent protocol.
pub fn init() {
    crate::kprintln!("Phase 11: agent protocol v1 initialized (session table ready)");
}
