//! Hardware-free console admission shared by the kernel and host regressions.
use core::sync::atomic::{AtomicU64, Ordering};

/// Permission belongs to this invocation, never to a shared persistent flag.
#[derive(Clone, Copy)]
pub(crate) enum Admission {
    Ordinary,
    Fatal,
}

/// Resolve the existing bounded console-wait limit for this caller alone.
/// Ordinary output declines; fatal output takes ownership and attempts UART.
pub(crate) fn claim_after_timeout(admission: Admission, owner: &AtomicU64, token: u64) -> bool {
    if !matches!(admission, Admission::Fatal) {
        return false;
    }
    owner.swap(token, Ordering::AcqRel);
    true
}
