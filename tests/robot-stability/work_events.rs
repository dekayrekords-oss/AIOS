
// Exclusive BSP owner before the ordinary desktop or shell starts.
// IRQ12 touches the existing AUX ring only. Do not construct another decoder.
pub(crate) fn work_reset() {
    arm_shell();
}

pub(crate) fn work_acquire() -> bool {
    if crate::desktop::session::is_running() { return false; }
    let p = probe();
    if !p.ready || !p.mouse_ready { return false; }
    work_reset();
    true
}

pub(crate) fn work_read(buf: &mut work_owner::Batch) -> Option<(usize,work_path::Drain)> {
    let d = driver();
    if !d.ready || !d.mouse_ready || d.post_unmask_fault.is_some() { return None; }
    super::telemetry::begin_poll();
    service(d, SERVICE_BUDGET);
    let mut count = 0;
    while count < buf.len() {
        let Some(item) = d.queue.pop_for(aios_ps2kbd::InputConsumer::Desktop) else { break; };
        buf[count] = item;
        count += 1;
    }
    let neutral = d.aux_held == 0 && d.buttons == 0 && d.button_latch.work_released()
        && d.dec.work_released() && d.mouse.work_aligned()
        && in_port(STATUS) & STATUS_OBF == 0
        && AUX_READ.load(Ordering::Acquire) == AUX_WRITE.load(Ordering::Acquire);
    let feed = work_path::Feed {
        keyboard_error: d.dec.malformed(),
        prefix_restart: d.dec.prefix_restarts(),
        release_error: d.dec.spurious_releases(),
        controller_error: d.class.status_errors(),
        protocol_error: d.class.protocol_dropped(),
        auxiliary_lost: AUX_DROPPED.load(Ordering::Acquire),
        mouse_resync: d.mouse.resync_dropped(),
        mouse_overflow: d.mouse.overflow_dropped(),
    };
    Some((count,work_path::Drain{feed,audit:d.queue.audit(),neutral}))
}
