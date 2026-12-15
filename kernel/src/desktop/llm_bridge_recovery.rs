//! Helper-exit recovery shared by the desktop glue and its host tests.
//!
//! A heartbeat proves initialization, not continued process life. Only the
//! process reaper establishes an exit; once observed, failure stays latched
//! until the window closes and replaces the transport state.

/// The helper can no longer forward an accepted request or its response.
pub const HELPER_EXITED_REASON: &str = "the assistant transport helper exited";

/// Poll the process reaper without waiting for a heartbeat. Any exit code,
/// including zero, ends the transport. Clear the PID so it is never reaped
/// twice or mistaken for a later process that reuses the slot.
pub fn reap_helper<F: FnMut(u16) -> Option<i64>>(
    pid: &mut u16,
    failed: &mut bool,
    mut reap: F,
) {
    if *pid != 0 && reap(*pid).is_some() {
        *pid = 0;
        *failed = true;
    }
}

/// Fail every still-outstanding request after a confirmed helper exit.
///
/// The caller first drains buffered terminal replies and removes their IDs.
/// Return `Some(count)` even when empty: the transport remains terminal and
/// must not resume worker supervision. Live helpers leave all requests alone.
pub fn fail_if_dead<F: FnMut(u64, &'static str)>(
    failed: bool,
    outstanding: &mut [u64],
    len: &mut usize,
    mut fail: F,
) -> Option<usize> {
    if !failed {
        return None;
    }
    let count = *len;
    *len = 0;
    for req_id in &outstanding[..count] {
        fail(*req_id, HELPER_EXITED_REASON);
    }
    Some(count)
}

/// Request-wait policy for the short `world_projector init` operation: three
/// shared mappings and context-header initialisation, with no model load or I/O.
/// Thirty seconds allows slow scheduling; it is a UI wait budget, not a proven
/// worst-case runtime. The caller supplies clock_ns_now() nanoseconds.
pub const PROJECTOR_WAIT_NS: u64 = 30_000_000_000;
pub const PROJECTOR_STALLED_REASON: &str = "the assistant context projector did not finish";

/// Only outstanding accepted requests arm this timer. A late projector exit
/// clears expiry, permitting fresh requests without closing the window.
pub struct ProjectorWait {
    since_ns: Option<u64>,
    expired: bool,
}

impl ProjectorWait {
    pub const fn new() -> Self {
        Self { since_ns: None, expired: false }
    }

    pub const fn expired(&self) -> bool {
        self.expired
    }

    /// Call after reaping and draining buffered replies. Completion wins over
    /// expiry on the same pass. A drained backlog disarms an unexpired timer.
    pub fn service<F: FnMut(u64, &'static str)>(
        &mut self,
        now_ns: u64,
        done: bool,
        outstanding: &mut [u64],
        len: &mut usize,
        mut fail: F,
    ) -> Option<usize> {
        if done {
            *self = Self::new();
            return None;
        }
        if !self.expired {
            if *len == 0 {
                self.since_ns = None;
                return None;
            }
            let start = *self.since_ns.get_or_insert(now_ns);
            if now_ns.saturating_sub(start) < PROJECTOR_WAIT_NS {
                return None;
            }
            self.expired = true;
        }
        let count = *len;
        *len = 0;
        for req_id in &outstanding[..count] {
            fail(*req_id, PROJECTOR_STALLED_REASON);
        }
        Some(count)
    }
}
