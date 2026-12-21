//! Clean helper stop: release its raw bridge mapping before returning.

pub(super) fn stop_bridge(
    bridge_handle: u64,
    unmap: impl FnOnce(u64) -> bool,
    mut report: impl FnMut(&str),
) -> isize {
    report("llm_bridge: stop\n");
    if unmap(bridge_handle) {
        0
    } else {
        report("llm_bridge: bridge unmap refused\n");
        7
    }
}
