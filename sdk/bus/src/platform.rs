//! The two kernel calls the core publisher/subscriber algorithms need.
//!
//! On the AIOS user target this is `userlib`; everywhere else (the host test
//! build) a wait never sleeps and a wake is a no-op.  The host tests exercise
//! the memory algorithms, not the scheduler, and keeping the switch here
//! means the wire-format code has no `cfg` in it.

#[cfg(all(target_arch = "x86_64", target_os = "none"))]
mod imp {
    use crate::header::WaitResult;

    pub fn wait_word(addr: u64, expected: u32, deadline_ms: u64) -> WaitResult {
        match userlib::wait_word(addr, expected, deadline_ms) {
            userlib::WAIT_WOKEN => WaitResult::Woken,
            userlib::WAIT_DIFFERED => WaitResult::Changed,
            userlib::WAIT_TIMED_OUT => WaitResult::Deadline,
            userlib::WAIT_CANCELLED => WaitResult::Cancelled,
            _ => WaitResult::Failed,
        }
    }

    pub fn wake_word(addr: u64, count: u64) {
        let _ = userlib::wake_word(addr, count);
    }

    pub fn now_ms() -> u64 {
        userlib::clock_ms()
    }
}

#[cfg(not(all(target_arch = "x86_64", target_os = "none")))]
mod imp {
    use crate::header::WaitResult;

    /// Host builds cannot park on a kernel wait queue.  Report "the value
    /// differed" so a caller's retry loop makes progress instead of sleeping.
    pub fn wait_word(_addr: u64, _expected: u32, _deadline_ms: u64) -> WaitResult {
        WaitResult::Changed
    }

    pub fn wake_word(_addr: u64, _count: u64) {}

    pub fn now_ms() -> u64 {
        0
    }
}

pub use imp::{now_ms, wait_word, wake_word};

/// Absolute deadline `timeout_ms` from now, or 0 (no deadline) for a zero
/// timeout, matching `SYS_WAIT`'s convention.
pub fn deadline_from_timeout(timeout_ms: u64) -> u64 {
    if timeout_ms == 0 {
        0
    } else {
        now_ms().saturating_add(timeout_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::header::WaitResult;

    #[test]
    fn a_zero_timeout_means_no_deadline() {
        assert_eq!(deadline_from_timeout(0), 0);
    }

    #[test]
    fn host_waits_report_that_the_value_changed() {
        // The host build must never look like it parked successfully.
        assert_eq!(wait_word(0, 0, 0), WaitResult::Changed);
        wake_word(0, 1);
    }
}
