//! DESKTOP-1 guest check: the compositor on the real GOP framebuffer.
//!
//! The host tests in `xtask/src/desktop_tests.rs` drive the exact kernel file,
//! but they cannot prove the two things only a guest can: that
//! `compositor::init_from_graphics` maps a real UEFI GOP descriptor, and that
//! `present` actually moves pixels through `graphics::with_surface`.
//!
//! One test, `desktop.compositor_smoke`, does both and leaves the screen as it
//! found it: a wall of dark wallpaper, no windows, no cursor.
//!
//! It SKIPs when the machine has no framebuffer (every headless gate machine),
//! and it never touches anything but its own windows.

use crate::desktop::compositor;
use crate::desktop::wm::{self, Rect, Rgb, Wallpaper, WindowKind, BUTTON_LEFT};
use crate::graphics;

/// Every check this module can run, so the skip and failure paths name them all.
const CHECKS: [&str; 3] = [
    "desktop.compositor_smoke",
    "desktop.assistant_window",
    "desktop.assistant_bridge",
];

/// Run the check. Returns `(passed, failed, skipped)` for the battery's tally.
///
/// The installer's answer is kept, not dropped: only [`wm::Startup::New`]
/// grants this battery ownership of the compositor and everything inside it,
/// and the one epilogue ([`release`]) returns all of that on every
/// post-install path — including a failed check, whose bodies report their
/// verdicts through the loop below instead of returning from here. A battery
/// that left its compositor installed took the desktop with it: the
/// session's boot then found an existing compositor and refused to adopt it
/// (the first review finding), so a default boot never reached the desktop. A
/// preexisting compositor belongs to whoever installed it, so the checks
/// SKIP rather than touching or freeing another owner's state.
pub fn run() -> (u32, u32, u32) {
    let mut passed = 0;
    let mut failed = 0;
    let mut skipped = 0;

    let Some(desc) = graphics::descriptor() else {
        for name in CHECKS {
            crate::kprintln!("[TEST:BEGIN] {name}");
            crate::kprintln!("[TEST:SKIP] {name} reason=\"no GOP framebuffer\"");
            skipped += 1;
        }
        return (passed, failed, skipped);
    };
    if desc.width < 320 || desc.height < 240 {
        for name in CHECKS {
            crate::kprintln!("[TEST:BEGIN] {name}");
            crate::kprintln!(
                "[TEST:SKIP] {name} reason=\"framebuffer {}x{} is smaller than 320x240\"",
                desc.width,
                desc.height
            );
            skipped += 1;
        }
        return (passed, failed, skipped);
    }
    let ownership = match compositor::init_from_graphics() {
        Ok(ownership) => ownership,
        Err(reason) => {
            for name in CHECKS {
                crate::kprintln!("[TEST:BEGIN] {name}");
                crate::kprintln!("[TEST:FAIL] {name} reason=\"{reason}\"");
                failed += 1;
            }
            return (passed, failed, skipped);
        }
    };
    // Nothing of ours to run, and nothing of ours to release: the compositor,
    // its windows and its surfaces are whoever installed them's, so the
    // battery does not touch them.
    if ownership != wm::Startup::New {
        for name in CHECKS {
            crate::kprintln!("[TEST:BEGIN] {name}");
            crate::kprintln!(
                "[TEST:SKIP] {name} reason=\"a compositor already exists; leaving it to its owner\""
            );
            skipped += 1;
        }
        return (passed, failed, skipped);
    }

    for (name, check) in [
        (
            "desktop.compositor_smoke",
            body as fn(&str, usize, usize) -> Result<&'static str, &'static str>,
        ),
        (
            "desktop.assistant_window",
            assistant_body as fn(&str, usize, usize) -> Result<&'static str, &'static str>,
        ),
        (
            "desktop.assistant_bridge",
            bridge_body as fn(&str, usize, usize) -> Result<&'static str, &'static str>,
        ),
    ] {
        crate::kprintln!("[TEST:BEGIN] {name}");
        match check(name, desc.width, desc.height) {
            Ok(detail) => {
                crate::kprintln!("[TEST:PASS] {name} {detail}");
                passed += 1;
            }
            Err(reason) => {
                crate::kprintln!("[TEST:FAIL] {name} reason=\"{reason}\"");
                failed += 1;
            }
        }
    }
    // One epilogue for every post-install path: the check bodies above return
    // their verdicts through the tally, so a failed check releases exactly
    // what a passed one does. A refusal is a failed check, never a claimed
    // cleanup: something of ours is still installed, and the session's boot
    // then refuses to adopt what the battery could not release.
    crate::kprintln!("[TEST:BEGIN] desktop.compositor_release");
    match release() {
        Ok(()) => {
            crate::kprintln!("[TEST:PASS] desktop.compositor_release");
            passed += 1;
        }
        Err(reason) => {
            crate::kprintln!("[TEST:FAIL] desktop.compositor_release reason=\"{reason}\"");
            failed += 1;
        }
    }
    (passed, failed, skipped)
}

/// Return everything the battery installed: the assistant window and its
/// state first, then the compositor.
///
/// This is the one cleanup epilogue [`run`] runs on every post-install path,
/// so a failed check releases exactly what a passed one does.
///
/// The order is ownership: the assistant window lives *inside* the compositor,
/// so disposing the compositor first would leave its id dangling. A refused
/// destroy keeps the window and its surface, so the compositor is then left
/// in place rather than freed under a window that is still out there.
///
/// `Err` when a refusal leaves something installed, and the caller reports
/// that instead of assuming a cleanup that did not happen.
fn release() -> Result<(), &'static str> {
    // The window and its state only — not `close`, which also stops the
    // transport; the transport stop comes after, unconditionally, because a
    // failed check can leave it running with the window already gone.
    if crate::desktop::assistant_window::win().is_some() {
        if let Err(reason) = crate::desktop::assistant_window::dispose_window() {
            return Err(reason);
        }
    }
    // This battery's own transport: the checks start it, and at battery time
    // no other transport can exist — the session has not booted yet.
    crate::desktop::llm_bridge_glue::stop();
    if wm::dispose_owned().is_err() {
        return Err("the compositor refused its disposal");
    }
    Ok(())
}

/// DESKTOP-7: the assistant's transport end to end. A prompt goes into the
/// panel, the helper forwards it to `agent/llm/request`, the worker answers on
/// `agent/llm/response`, and the reply lands in the transcript. The transport
/// is torn down on every exit path, so no helper or worker outlives the check.
fn bridge_body(name: &str, width: usize, height: usize) -> Result<&'static str, &'static str> {
    let result = bridge_inner(name, width, height);
    crate::desktop::llm_bridge_glue::stop();
    result
}

fn bridge_inner(_name: &str, width: usize, height: usize) -> Result<&'static str, &'static str> {
    use crate::desktop::assistant_window;

    // Every region this check causes must be back by the end, so the baseline
    // is taken before anything is created.
    let regions_before = crate::mm::shared_channel::active_count();

    let frame_w = (width as i32 / 2).max(160) as u32;
    let frame_h = (height as i32 - 40).max(120) as u32;
    let rect = Rect::new(16, 16, frame_w, frame_h);
    if assistant_window::win().is_none() {
        assistant_window::open(rect).ok_or("the assistant window refused to open")?;
    }

    // The tiny M2 fixture's vocabulary is four tokens (`<pad>`, `<bos>`,
    // `<eos>`, `A`) and the tokenizer is byte-level, so the only prompt it can
    // encode is a run of `A`. A real model (MODEL-1) replaces this; what this
    // check proves is the transport, not the prose.
    let Some(req_id) = assistant_window::say("AAAA") else {
        return Err("say() found no assistant window");
    };
    if !pump_until_settled(8_000_000_000) {
        return Err("the reply never arrived");
    }
    // The panel must show the model's text, not the transport's error: an
    // error reply would also settle the request, so it is refused explicitly.
    if assistant_window::reply_failed(req_id) {
        return Err("the reply came back as an error");
    }
    if !assistant_window::reply_ready(req_id) {
        return Err("the reply arrived empty");
    }

    // A SECOND answerable prompt in the SAME transport. Every earlier gate
    // asked one answerable question per transport, which is why it never saw
    // that a new worker re-opening `agent/llm/response` used to leave the ring
    // with `tail > head`: the topic answered once and was dead afterwards.
    let Some(second) = assistant_window::say("AAAA") else {
        return Err("say() found no assistant window");
    };
    if !pump_until_settled(8_000_000_000) {
        return Err("the second reply never arrived");
    }
    if assistant_window::reply_failed(second) {
        return Err("the second reply came back as an error");
    }
    if !assistant_window::reply_ready(second) {
        return Err("the second reply arrived empty");
    }

    // A prompt the model cannot encode must fail honestly rather than hang: the
    // worker exits, the transport notices, and the panel shows `err>`.
    let Some(bad) = assistant_window::say("what is a ring buffer?") else {
        return Err("say() found no assistant window");
    };
    if !pump_until_settled(8_000_000_000) {
        return Err("an unanswerable prompt left the panel pending");
    }
    if !assistant_window::reply_failed(bad) {
        return Err("an unanswerable prompt did not show an error");
    }

    // LLM-PAR: four answerable prompts at once, all inside one worker lifetime.
    // Before continuous batching the second prompt waited for the first whole
    // reply; now the four sequences interleave and stream. A new spawn during
    // the burst would mean the worker died or the transport fell back.
    let spawns_before = crate::desktop::llm_bridge_glue::stats().worker_spawns;
    let mut burst = [0u64; 4];
    let mut sent_ns = [0u64; 4];
    for (i, id) in burst.iter_mut().enumerate() {
        *id = assistant_window::say("AAAA").ok_or("say() found no assistant window")?;
        sent_ns[i] = crate::syscall::clock_ns_now();
    }
    if !pump_until_settled(20_000_000_000) {
        return Err("a concurrent burst never settled");
    }
    for i in 0..burst.len() {
        if assistant_window::reply_failed(burst[i]) {
            return Err("a concurrent reply came back as an error");
        }
        if !assistant_window::reply_ready(burst[i]) {
            return Err("a concurrent reply arrived empty");
        }
        let now = crate::syscall::clock_ns_now();
        crate::kprintln!(
            "[DESKTOP] assistant concurrent req={} latency_ms={}",
            burst[i],
            now.saturating_sub(sent_ns[i]) / 1_000_000
        );
    }
    if crate::desktop::llm_bridge_glue::stats().worker_spawns != spawns_before {
        return Err("the concurrent burst needed another worker");
    }

    // The exchange is in the transcript; put it on the framebuffer too, so a
    // screendump taken right after this check shows the reply in the panel.
    if crate::desktop::compositor::present() == 0 {
        return Err("the exchange did not reach the framebuffer");
    }

    let stats = crate::desktop::llm_bridge_glue::stats();
    crate::kprintln!(
        "[DESKTOP] assistant bridge: submitted={} completed={} received={} workers={} exits={} last_code={} alive={} published={} forwarded={} refusals={} bad_status={}",
        stats.submitted,
        stats.completed,
        stats.received,
        stats.worker_spawns,
        stats.worker_exits,
        stats.last_worker_code,
        stats.helper_alive,
        stats.requests_published,
        stats.responses_forwarded,
        stats.refusals,
        stats.bad_status
    );
    if !stats.started {
        return Err("the transport never came up");
    }

    // PageUp/PageDown move the scroll position. Long prompts are what outgrow
    // the view here: the check's window is half the screen, so a 180-byte
    // prompt wraps to about six lines.
    // The check's own window is half the screen wide, so a 180-byte prompt
    // wraps to about six lines here, not fifteen: twelve of them are what it
    // takes to outgrow a 41-row view. They go in batches of three, because the
    // window queues at most `MAX_PENDING` prompts and a prompt dropped from
    // that queue would leave its reply streaming for ever.
    for _ in 0..4 {
        for _ in 0..3 {
            let long: alloc::string::String = core::iter::repeat('A').take(180).collect();
            if assistant_window::say(long.as_str()).is_none() {
                return Err("say() found no assistant window");
            }
        }
        if !pump_until_settled(20_000_000_000) {
            return Err("a batch of long prompts never settled");
        }
    }
    if assistant_window::scroll() != 0 {
        return Err("the transcript is scrolled before any key");
    }
    for key in [aios_ps2kbd::Key::PgUp, aios_ps2kbd::Key::PgUp] {
        crate::desktop::wm::handle_key(&aios_ps2kbd::KeyEvent {
            key,
            action: aios_ps2kbd::Action::Press,
            mods: aios_ps2kbd::Modifiers::default(),
            extended: true,
            make: 0,
        });
    }
    assistant_window::service();
    let back = assistant_window::scroll();
    if back == 0 {
        return Err("PageUp did not scroll the transcript");
    }
    for key in [
        aios_ps2kbd::Key::PgDn,
        aios_ps2kbd::Key::PgDn,
        aios_ps2kbd::Key::PgDn,
    ] {
        crate::desktop::wm::handle_key(&aios_ps2kbd::KeyEvent {
            key,
            action: aios_ps2kbd::Action::Press,
            mods: aios_ps2kbd::Modifiers::default(),
            extended: true,
            make: 0,
        });
    }
    assistant_window::service();
    if assistant_window::scroll() != 0 {
        return Err("PageDown did not scroll back to the newest text");
    }
    crate::kprintln!(
        "[DESKTOP] assistant scroll: PageUp moved {} rows, PageDown returned to 0",
        back
    );
    // Leave the transcript scrolled back, so a screendump taken right after
    // this check shows the thumb away from the bottom.
    crate::desktop::wm::handle_key(&aios_ps2kbd::KeyEvent {
        key: aios_ps2kbd::Key::PgUp,
        action: aios_ps2kbd::Action::Press,
        mods: aios_ps2kbd::Modifiers::default(),
        extended: true,
        make: 0,
    });
    assistant_window::service();
    if assistant_window::scroll() == 0 {
        return Err("the final PageUp did not scroll");
    }

    // The launcher closes and reopens this window. Closing takes the transport
    // down, so reopening has to bring it back — twice, because the second cycle
    // is the one that would leak a region or a helper if the start were not
    // idempotent.
    for cycle in 0..2 {
        assistant_window::close();
        if assistant_window::win().is_some() {
            return Err("closing the assistant left a window behind");
        }
        assistant_window::open(rect).ok_or("the assistant window refused to reopen")?;
        let Some(again) = assistant_window::say("AAAA") else {
            return Err("say() found no window after a reopen");
        };
        if !pump_until_settled(8_000_000_000) {
            return Err("no reply after a reopen");
        }
        if assistant_window::reply_failed(again) {
            return Err("the reply after a reopen came back as an error");
        }
        if !assistant_window::reply_ready(again) {
            return Err("the reply after a reopen arrived empty");
        }
        crate::kprintln!("[DESKTOP] assistant bridge: reopen cycle {cycle} answered");
    }

    // The key guard: sixteen typed exchanges must all arrive, with nothing
    // dropped on the way. Each exchange is four `A` presses and an Enter, fed
    // through the window manager exactly as the session's key path does, with
    // the window's own service between keys.
    let before = assistant_window::message_count();
    for _ in 0..16 {
        for _ in 0..4 {
            crate::desktop::wm::handle_key(&aios_ps2kbd::KeyEvent {
                key: aios_ps2kbd::Key::A,
                action: aios_ps2kbd::Action::Press,
                mods: aios_ps2kbd::Modifiers {
                    shift: true,
                    ..aios_ps2kbd::Modifiers::default()
                },
                extended: false,
                make: 0,
            });
            assistant_window::service();
        }
        crate::desktop::wm::handle_key(&aios_ps2kbd::KeyEvent {
            key: aios_ps2kbd::Key::Enter,
            action: aios_ps2kbd::Action::Press,
            mods: aios_ps2kbd::Modifiers::default(),
            extended: false,
            make: 0,
        });
        assistant_window::service();
    }
    let typed = assistant_window::message_count().saturating_sub(before);
    let dropped = crate::desktop::wm::dropped_keys(
        assistant_window::win().ok_or("no assistant window for the key guard")?,
    );
    crate::kprintln!(
        "[DESKTOP] assistant keys: typed_exchanges=16 messages_added={} dropped_keys={}",
        typed,
        dropped
    );
    if dropped != 0 {
        return Err("the window's key ring dropped events");
    }
    if typed != 32 {
        return Err("a typed exchange did not reach the transcript");
    }

    // A long session: 200 exchanges of the longest prompt the input line takes.
    // The transcript is bounded by text, not by a count, and the heap must show
    // it.
    for _ in 0..200 {
        let long: alloc::string::String = core::iter::repeat('A').take(192).collect();
        if assistant_window::say(long.as_str()).is_none() {
            return Err("say() found no assistant window");
        }
    }
    let free = crate::mm::heap::size_bytes().saturating_sub(crate::mm::heap::used_bytes());
    crate::kprintln!(
        "[DESKTOP] assistant history: exchanges=200 messages={} free_heap={}",
        assistant_window::message_count(),
        free
    );
    // Leave the long chat scrolled up, so a screendump taken right after this
    // check shows a long transcript with the thumb away from the bottom.
    for _ in 0..3 {
        crate::desktop::wm::handle_key(&aios_ps2kbd::KeyEvent {
            key: aios_ps2kbd::Key::PgUp,
            action: aios_ps2kbd::Action::Press,
            mods: aios_ps2kbd::Modifiers::default(),
            extended: true,
            make: 0,
        });
        assistant_window::service();
    }
    if assistant_window::scroll() == 0 {
        return Err("the long chat did not scroll up");
    }
    // Put the final state on the framebuffer. Everything after the third phase
    // — the scroll, the key guard, the long chat and this last PageUp — is
    // drawn into the window but never presented, so a screendump taken after
    // this check would show a stale frame from phase three.
    let blitted = crate::desktop::compositor::present();
    crate::kprintln!("[DESKTOP] assistant final present: pixels={}", blitted);

    // Leave nothing behind: the transport down, and every region it took back
    // in the pool.
    crate::desktop::llm_bridge_glue::stop();
    let regions_after = crate::mm::shared_channel::active_count();
    if regions_after != regions_before {
        return Err("repeated close and reopen leaked shared regions");
    }

    Ok("bridge=ok reply=ok error=ok scroll=ok reopen=ok worker=ok")
}

/// Pump the window's own loop until nothing is pending or the budget runs out.
///
/// The helper and the worker are separate processes: this thread only spins,
/// and a line a second keeps the serial alive while they run.
fn pump_until_settled(budget_ns: u64) -> bool {
    use crate::desktop::assistant_window;

    let start = crate::syscall::clock_ns_now();
    let deadline = start.saturating_add(budget_ns);
    let mut next_note = start.saturating_add(1_000_000_000);
    loop {
        // The desktop session steps the scheduler for every user process; this
        // check runs in the battery, before the session exists, so it steps for
        // itself — without it the helper and the worker never run.
        crate::desktop::session::step_scheduler();
        assistant_window::service();
        if assistant_window::pending() == 0 {
            return true;
        }
        let now = crate::syscall::clock_ns_now();
        if now >= deadline {
            return false;
        }
        if now >= next_note {
            next_note = now.saturating_add(1_000_000_000);
            crate::kprintln!(
                "[DESKTOP] assistant bridge: waiting pending={} queued={}",
                assistant_window::pending(),
                assistant_window::pending_prompts()
            );
        }
        core::hint::spin_loop();
    }
}

/// DESKTOP-7: the assistant chat panel in a real window, streamed into the
/// framebuffer. Two requests are in flight at once and their chunks interleave,
/// which is what the LLM parallelism rule asks the panel to survive.
fn assistant_body(_name: &str, width: usize, height: usize) -> Result<&'static str, &'static str> {
    use crate::desktop::assistant::{Assistant, LlmEvent};

    let dark = Rgb::rgb(12, 14, 18);
    wm::set_wallpaper(Wallpaper::Solid(dark));
    wm::damage_all();

    let frame_w = (width as i32 / 2).max(160);
    let frame_h = (height as i32 - 40).max(120);
    let win = wm::create_window(
        "Assistant",
        Rect::new(16, 16, frame_w as u32, frame_h as u32),
    )
    .map_err(|_| "assistant window refused")?;
    let client = wm::window_client_rect(win).ok_or("no client rect")?;

    // 8x8 cells inside the client area.
    let cols = (client.w as usize / 8).max(8);
    let rows = (client.h as usize / 8).max(4);
    let mut panel = Assistant::new(cols, rows);

    let first = panel.submit("what is a ring buffer?");
    let second = panel.submit("and a fence?");
    if panel.pending() != 2 {
        return Err("two requests are not both in flight");
    }

    // Interleaved chunks from two requests, then one finished, one still running.
    panel.on_event(LlmEvent::Chunk {
        req_id: first,
        chunk_index: 0,
        text: "A ring buffer ",
    });
    panel.on_event(LlmEvent::Chunk {
        req_id: second,
        chunk_index: 0,
        text: "A fence ",
    });
    panel.on_event(LlmEvent::Chunk {
        req_id: first,
        chunk_index: 1,
        text: "is a fixed-size queue.",
    });
    panel.on_event(LlmEvent::Done {
        req_id: first,
        tokens: 8,
    });
    if panel.pending() != 1 {
        return Err("the finished request is still counted as pending");
    }
    if panel.reply_text(first) != Some("A ring buffer is a fixed-size queue.") {
        return Err("the first reply did not assemble from its chunks");
    }
    if panel.reply_text(second) != Some("A fence ") {
        return Err("the second reply was overwritten by the first");
    }
    if panel.reordered_chunks() != 0 || panel.dropped_events() != 0 {
        return Err("interleaved chunks were reordered or dropped");
    }

    // Render into the window surface and mark only what changed.
    let mut damage_rows = 0usize;
    let mut full = false;
    wm::with_window_surface(win, |surface| {
        let first_render = panel.render(surface, 8, 8);
        full = first_render.full;
        let second_render = panel.render(surface, 8, 8);
        if !second_render.is_empty() {
            damage_rows = usize::MAX;
        }
    })
    .ok_or("no window surface")?;
    if !full {
        return Err("the first render was not a full repaint");
    }
    if damage_rows != 0 {
        return Err("a second render with no change still reported damage");
    }
    wm::damage_window(win);
    if compositor::present() == 0 {
        return Err("the assistant window did not reach the framebuffer");
    }

    // A token arriving after the first paint must be cheap: one row or two.
    panel.on_event(LlmEvent::Chunk {
        req_id: second,
        chunk_index: 1,
        text: "orders memory.",
    });
    let mut rows_changed = 0usize;
    wm::with_window_surface(win, |surface| {
        rows_changed = panel.render(surface, 8, 8).count;
    })
    .ok_or("no window surface")?;
    if rows_changed == 0 || rows_changed > 4 {
        return Err("a token repainted the wrong amount");
    }
    for row in 0..rows_changed {
        let y = client.y + (row as i32) * 8;
        wm::damage_window_rect(win, Rect::new(0, (row as i32) * 8, client.w, 8));
        let _ = y;
    }
    if compositor::present() == 0 {
        return Err("the streamed token did not reach the framebuffer");
    }

    wm::destroy_window(win);
    wm::set_wallpaper(Wallpaper::Solid(dark));
    wm::damage_all();
    compositor::present();
    Ok("requests=2 interleaved=ok stream=ok rows=small")
}

/// The check itself, so the caller owns the marker lines. `Err` is a static
/// reason: nothing here allocates a message.
fn body(name: &str, width: usize, height: usize) -> Result<&'static str, &'static str> {
    let format = wm::screen().ok_or("compositor has no screen")?.format;
    let dark = Rgb::rgb(12, 14, 18);
    let ink = Rgb::rgb(220, 60, 60);
    wm::set_wallpaper(Wallpaper::Solid(dark));
    wm::damage_all();

    // A top bar panel and two frames, sized from the screen so any resolution
    // that passed the guard works.
    let bar_h = 28i32.min(height as i32 / 6);
    let bar = wm::create_window_with(
        "AIOS",
        Rect::new(0, 0, width as u32, bar_h as u32),
        WindowKind::Panel,
    )
    .map_err(|_| "top bar panel refused")?;
    let frame_w = (width as i32 / 2).max(64);
    let frame_h = (height as i32 - bar_h - 24).max(64);
    let win = wm::create_window(
        "smoke",
        Rect::new(16, bar_h + 8, frame_w as u32, frame_h as u32),
    )
    .map_err(|_| "frame refused")?;
    let other = wm::create_window(
        "other",
        Rect::new(32 + frame_w, bar_h + 8, frame_w as u32, frame_h as u32),
    )
    .map_err(|_| "second frame refused")?;

    // Paint a known block into the frame's client area, then present.
    let client = wm::window_client_rect(win).ok_or("no client rect")?;
    let ink_px = ink.to_pixel(format);
    wm::with_window_surface(win, |s| s.fill_rect(0, 0, 8, 8, ink_px)).ok_or("no window surface")?;
    wm::damage_window(win);
    let blitted = compositor::present();
    if blitted == 0 {
        return Err("present transferred nothing");
    }
    let seen = wm::back_buffer_pixel(client.x as usize, client.y as usize);
    if seen != Some(ink_px) {
        return Err("client pixels did not reach the back buffer");
    }

    // Nothing damaged means nothing transferred.
    if compositor::present() != 0 {
        return Err("an undamaged present still transferred pixels");
    }

    // Press the title bar, drag, release: the frame follows the cursor.
    let bar_rect = wm::title_bar_rect(wm::window_rect(win).ok_or("no frame")?);
    wm::set_pointer(bar_rect.x + 8, bar_rect.y + 4);
    let state = wm::handle_pointer(0, 0, BUTTON_LEFT);
    if state.drag != Some(win) {
        return Err("a title-bar press did not start a drag");
    }
    if wm::focused() != Some(win) {
        return Err("the pressed frame did not take focus");
    }
    wm::handle_pointer(12, 6, BUTTON_LEFT);
    let moved = wm::window_rect(win).ok_or("frame vanished mid-drag")?;
    if moved.x != 16 + 12 || moved.y != bar_h + 8 + 6 {
        return Err("the drag did not carry the frame with the cursor");
    }
    if compositor::present() == 0 {
        return Err("the drag did not damage anything to present");
    }
    if wm::handle_pointer(0, 0, 0).drag.is_some() {
        return Err("release did not end the drag");
    }

    // Keys go to the focused window.
    let ev = aios_ps2kbd::KeyEvent {
        key: aios_ps2kbd::Key::A,
        action: aios_ps2kbd::Action::Press,
        mods: aios_ps2kbd::Modifiers::default(),
        extended: false,
        make: 0x1E,
    };
    if wm::handle_key(&ev) != Some(win) {
        return Err("a key did not reach the focused window");
    }
    if wm::poll_key(win).map(|k| k.key) != Some(aios_ps2kbd::Key::A) {
        return Err("the key did not come back out of the window queue");
    }

    // Focus moves on click; the other frame answers afterwards.
    wm::focus(other);
    if wm::handle_key(&ev) != Some(other) {
        return Err("focus did not redirect the next key");
    }

    // Leave the screen as we found it.
    wm::destroy_window(win);
    wm::destroy_window(other);
    wm::destroy_window(bar);
    wm::set_cursor_visible(false);
    wm::set_wallpaper(Wallpaper::Solid(dark));
    wm::damage_all();
    compositor::present();

    let _ = name;
    Ok("windows=3 present=ok drag=ok keys=ok")
}
