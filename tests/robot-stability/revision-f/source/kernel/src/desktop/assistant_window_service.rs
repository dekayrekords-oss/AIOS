/// One iteration of the window's own loop, called from the session's service:
///
/// 1. drain the keys the window manager routed to this window into the panel's
///    input line (Enter submits, which puts the message in the transcript);
/// 2. hand every prompt the transport has not accepted yet to the bridge, and
///    feed every chunk that came back into the panel;
/// 3. render the panel into the window's surface;
/// 4. mark only the rows that changed.
///
/// Nothing here waits: a prompt the bridge refuses stays queued for the next
/// tick unless the transport reports a failure; a reply that has not arrived
/// is simply not rendered yet.
pub fn service() {
    let Some(s) = state() else {
        return;
    };
    let win = s.win;
    // Keys arrive as events, not bytes: PageUp and PageDown scroll the
    // transcript by half a screen, and everything else is the input line's
    // byte stream. A key that makes no byte (a release, a modifier) is simply
    // dropped here, which is what the byte path did with it.
    let (_, rows) = s.panel.size();
    let half = (rows / 2).max(1) as i32;
    while let Some(event) = wm::poll_key(win) {
        #[cfg(target_os = "uefi")]
        if local_key(s, event) { continue; }
        match (event.key, event.action) {
            (aios_ps2kbd::Key::PgUp, aios_ps2kbd::Action::Press | aios_ps2kbd::Action::Repeat) => {
                s.panel.scroll_by(half)
            }
            (aios_ps2kbd::Key::PgDn, aios_ps2kbd::Action::Press | aios_ps2kbd::Action::Repeat) => {
                s.panel.scroll_by(-half)
            }
            _ => {
                let Some(byte) = aios_ps2kbd::shell_byte(event) else {
                    continue;
                };
                if matches!(byte, b'\n' | b'\r') && !s.panel.input().is_empty() {
                    if super::assistant::admission::queue_slot(
                        &mut s.pending, MAX_PENDING, &mut super::assistant::admission::HeapReserve,
                    ).is_err() {
                        s.panel.refuse(super::assistant::QUEUE_REFUSED);
                        continue;
                    }
                }
                if let Some(prompt) = s.panel.input_byte(byte) {
                    let req_id = s.panel.last_req_id().unwrap_or(0);
                    if s.pending.len() >= MAX_PENDING {
                        drop_oldest(s);
                    }
                    s.pending.push(Pending {
                        text: prompt,
                        req_id,
                    });
                }
            }
        }
    }
    note_dropped_keys(s, win);

    #[cfg(target_os = "uefi")]
    if s.local.is_some() {
        service_local(s);
        render(s, win);
        return;
    }

    // Transport out: what the bridge accepted is gone from the queue.
    let mut i = 0;
    while i < s.pending.len() {
        if super::llm_bridge_glue::submit(&s.pending[i].text, s.pending[i].req_id) {
            s.pending.remove(i);
        } else {
            i += 1;
        }
    }
    // Transport in: routed by `req_id`, so any number of replies can interleave.
    let panel = &mut s.panel;
    super::llm_bridge_glue::service(&mut |event: LlmEvent<'_>| {
        let _ = panel.on_event(event);
    });

    // Drain accepted IDs first: submit can discover a failure while a
    // successful reply is already buffered. Only prompts still owned by this
    // queue need a local failure; the transport settles every accepted ID.
    if let Some(reason) = super::llm_bridge_glue::failure_reason() {
        for pending in &s.pending {
            let _ = s.panel.fail_request(pending.req_id, reason);
        }
        s.pending.clear();
    }

    render(s, win);
}
