//! DESKTOP-7 — the assistant transport's start-attempt policy.
//!
//! [`super::llm_bridge_glue`] can only run in the kernel: it owns the shuttle
//! regions and spawns the helper. The accounting that decides whether to try to
//! bring the transport up, whether it is up, and whether the window has to fail
//! its queued prompts is pure, so it lives here and the host tests compile this
//! exact file (no `crate::`, no allocator).
//!
//! Attempts are counted per start call, not per tick. The window calls `submit`
//! once per pending prompt on every service pass, so several prompts typed while
//! the transport is down can spend several attempts in **one** tick; three
//! consecutive failures are enough to give up. That is deliberate and documents
//! the current policy: the retry budget is three consecutive starts, and a start
//! that succeeds on any of them — including the third — delivers the prompt.
//! Time-based retry (one attempt per tick) would be a separate product decision.

/// Consecutive start attempts before the transport is declared down for this
/// window. [`super::llm_bridge_glue::stop`] replaces the glue (and with it this
/// gate) with a fresh one, so closing and reopening the assistant tries again.
pub const MAX_START_ATTEMPTS: u32 = 3;

/// The start-attempt state machine for one window's transport.
///
/// `begin` reserves an attempt, the caller performs the start, and `finish`
/// records the result. Keeping the reservation separate from the result is what
/// lets the failure flag be set on the **failed attempt itself**: the window
/// checks `gave_up` after the queue drain on the same tick, and a prompt typed
/// meanwhile must see the error line then, not one tick later.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StartGate {
    /// Attempts spent so far, including the one in flight.
    attempts: u32,
    /// The transport is up.
    started: bool,
    /// Every attempt is spent and the transport is down for this window.
    failed: bool,
}

impl StartGate {
    /// A fresh window that has not tried yet.
    pub const fn new() -> Self {
        Self {
            attempts: 0,
            started: false,
            failed: false,
        }
    }

    /// Whether the transport is up.
    pub const fn is_started(&self) -> bool {
        self.started
    }

    /// Whether every attempt is spent and nothing queued can ever be answered.
    pub const fn gave_up(&self) -> bool {
        self.failed
    }

    /// Reserve one start attempt.
    ///
    /// `false` means the caller must not start: the transport is already up, it
    /// has given up, or the attempt budget is somehow spent without the failure
    /// flag (which this arm repairs, so an accounting bug cannot loop a start
    /// forever). `true` means one attempt was counted; its result must be
    /// reported to [`finish`](Self::finish).
    pub fn begin(&mut self) -> bool {
        if self.started || self.failed {
            return false;
        }
        if self.attempts >= MAX_START_ATTEMPTS {
            self.failed = true;
            return false;
        }
        self.attempts += 1;
        true
    }

    /// Record the result of the attempt [`begin`](Self::begin) allowed.
    ///
    /// Returns `up` unchanged, so the caller can use this as the one start
    /// result. A failed last attempt sets [`gave_up`](Self::gave_up) here, on
    /// the attempt itself.
    pub fn finish(&mut self, up: bool) -> bool {
        self.started = up;
        if !up && self.attempts >= MAX_START_ATTEMPTS {
            self.failed = true;
        }
        up
    }
}
