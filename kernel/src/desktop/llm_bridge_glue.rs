//! DESKTOP-7 — the kernel side of the assistant's transport.
//!
//! [`super::llm_bridge`] is the pure protocol and `user/llm_bridge` is the
//! helper that owns the two bus topics. This module is the kernel that owns the
//! shuttle region, spawns the helper, supervises the LLM worker that answers,
//! and turns what comes back into panel events:
//!
//! ```text
//!   assistant_window        kernel (here)                user space
//!   ----------------        --------------                ----------
//!   say()/Enter  ------->   submit()  --- bridge --->    llm_bridge helper
//!   on_event()    <-------  drain()   <-- bridge ----    (agent/llm/request,
//!                                                         agent/llm/response)
//!                                                              ^
//!                                              m2_llm_worker par  (answers)
//! ```
//!
//! Nothing here ever waits. The session loop calls [`service`] once per tick;
//! a submission the bridge refuses is retried on the next tick, a response that
//! has not arrived is simply not there, and the worker is spawned only when
//! there is a request it has not answered yet.
//!
//! This module does **not** step the scheduler: the two user processes it needs
//! run because the caller gives them CPU (`session::step_scheduler` for the
//! desktop, the guest check for itself). A caller that never steps gets no
//! helper, no worker and no reply.
//!
//! ## The region is shared memory, and that is deliberate
//!
//! The kernel derives a `&mut BridgeRegion` from a raw pointer once per tick
//! and calls the pure accessors, so the two sides cannot drift apart on the
//! ring arithmetic. The helper writes only `req_tail`, `resp_head`,
//! `helper_alive`, `requests_published`, `responses_forwarded`,
//! `resp_full_refusals` and the `resps[]` slots; the kernel writes only
//! `req_head`, `resp_tail`, `req_full_refusals`, `stop` and the `reqs[]`
//! slots. No field is written by both, and every decision this module makes
//! about the other side reads a **volatile** snapshot of the header taken once
//! per tick, so no decision can use a value the compiler cached across ticks.
//!
//! Desktop thread only, like the rest of `wm`.

#[path = "llm_bridge_recovery.rs"]
mod recovery;

use core::cell::UnsafeCell;

#[cfg(not(test))]
use crate as env;
#[cfg(test)]
use super::llm_bridge_test_support as env;

use env::ipc::{ObjectKind, Rights};
use env::mm::shared_channel::{self, RegionId};
use env::mm::shm_model;
use env::proc::{self, HandleGrant};

use super::assistant::LlmEvent;
use super::llm_bridge::{
    self, BridgeHeader, BridgeRegion, STATUS_ABORTED, STATUS_DONE, STATUS_ERROR,
    STATUS_PROMPT_TOO_LONG, STATUS_RUNNING, TEXT_CAP,
};
use super::llm_start_gate::{MAX_START_ATTEMPTS, StartGate};

/// Pages a topic payload region needs: one header page plus sixteen 256-byte
/// slots is exactly two pages, which is what `Config::required_bytes` asks for
/// on `agent/llm/request` and `agent/llm/response`.
const PAYLOAD_PAGES: u64 = 2;

/// Pages an SPSC tail region needs.
const TAIL_PAGES: u64 = 1;

/// Region indexes, so the grants and the argv placeholders cannot disagree.
const NOW: usize = 0;
const DELTA_DATA: usize = 1;
const DELTA_TAIL: usize = 2;
const REQ_DATA: usize = 3;
const REQ_TAIL: usize = 4;
const RESP_DATA: usize = 5;
const RESP_TAIL: usize = 6;
const BRIDGE: usize = 7;
const REGIONS: usize = 8;

/// Generation budget asked of the worker for every request.
const MAX_TOKENS: u32 = 32;

/// How long after a spawn another one may be attempted. The `par` worker has
/// no request cap: it stays until the transport is stopped or its idle
/// deadline passes, so one model load serves every prompt in the window.
/// [`supervise`] starts a fresh worker whenever the previous one has exited.
const RESPAWN_GAP_NS: u64 = 250_000_000;

/// Worker spawns allowed without a single response coming back. A request that
/// can never be answered costs this many spawns and then stops, rather than
/// spinning a worker forever.
const MAX_IDLE_SPAWNS: u32 = 8;

/// Why a prompt is failed once the transport has given up. The window shows it
/// in place of the reply, the same way a worker failure is shown.
pub const START_FAILED_REASON: &str = "the assistant transport could not start";

/// No calibrated time source means neither startup nor worker deadlines work.
pub const CLOCK_UNAVAILABLE_REASON: &str = "the assistant monotonic clock is unavailable";

/// The helper was spawned but never opened its request publisher.
pub const HELPER_NOT_READY_REASON: &str = "the assistant transport helper did not become ready";

/// Requests the glue remembers as outstanding, so a worker that dies can fail
/// them. One shuttle ring's worth plus the window's own backlog.
const OUTSTANDING_CAP: usize = 16;

/// Consecutive quiet ticks before an armed failure fires. The caller steps the
/// scheduler once per tick (`session::step_scheduler`), so two quiet ticks in a
/// row means the helper had its turn twice and still forwarded nothing.
const FAIL_QUIET_TICKS: u32 = 2;

/// Counters, for a status line or a guest check.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BridgeStats {
    /// Whether the regions exist and the helper was spawned.
    pub started: bool,
    /// Requests queued into the shuttle.
    pub submitted: u64,
    /// Requests whose reply finished (done, error or aborted).
    pub completed: u64,
    /// Chunks taken off the response ring.
    pub received: u32,
    /// Submissions the bridge refused because its request ring was full.
    pub refusals: u32,
    /// Chunks carrying a status this build does not know.
    pub bad_status: u32,
    /// Workers started so far.
    pub worker_spawns: u32,
    /// Workers that exited.
    pub worker_exits: u32,
    /// Exit code of the last worker that exited.
    pub last_worker_code: i64,
    /// The helper's liveness counter, as of the last tick.
    pub helper_alive: u32,
    /// Requests the helper forwarded to the bus.
    pub requests_published: u32,
    /// Chunks the helper forwarded from the bus.
    pub responses_forwarded: u32,
}

struct Glue {
    /// The shuttle region, or null before [`start`] succeeds.
    region: *mut BridgeRegion,
    regions: [RegionId; REGIONS],
    projector_pid: u16,
    /// The context topics are initialised, so a worker may be spawned.
    projector_done: bool,
    /// The projector exited non-zero, so the context topics were not initialised.
    projector_failed: bool,
    projector_wait: recovery::ProjectorWait,
    // Reuse the elapsed startup wait policy, with a helper-specific reason.
    helper_wait: recovery::ProjectorWait,
    helper_pid: u16,
    /// A reaped helper cannot deliver replies. Keep its regions until stop.
    helper_failed: bool,
    clock_failed: bool,
    worker_pid: u16,
    /// The start-attempt policy: up, worth another try, or given up.
    start: StartGate,
    submitted: u64,
    completed: u64,
    received: u32,
    refusals: u32,
    bad_status: u32,
    worker_spawns: u32,
    worker_exits: u32,
    last_worker_code: i64,
    spawns_since_progress: u32,
    last_spawn_ns: u64,
    last_helper_alive: u32,
    last_published: u32,
    last_forwarded: u32,
    /// Requests accepted and not yet answered, oldest first.
    outstanding: [u64; OUTSTANDING_CAP],
    outstanding_len: usize,
    /// Chunks received when the current worker was spawned, so a worker that
    /// delivered nothing can be told apart from one that did.
    received_at_spawn: u32,
    /// A failure is armed but not fired: the helper may still hold a chunk.
    fail_armed: bool,
    /// Why, once it fires.
    fail_reason: &'static str,
    /// Consecutive ticks in which a drain took nothing and the helper's
    /// forwarded counter did not move.
    fail_quiet: u32,
    /// The helper's `responses_forwarded` when the quiet count was last reset.
    fail_forwarded: u32,
}

impl Glue {
    const fn new() -> Self {
        Self {
            region: core::ptr::null_mut(),
            regions: [0; REGIONS],
            projector_pid: 0,
            projector_done: false,
            projector_failed: false,
            projector_wait: recovery::ProjectorWait::new(),
            helper_wait: recovery::ProjectorWait::new(),
            helper_pid: 0,
            helper_failed: false,
            clock_failed: false,
            worker_pid: 0,
            start: StartGate::new(),
            submitted: 0,
            completed: 0,
            received: 0,
            refusals: 0,
            bad_status: 0,
            worker_spawns: 0,
            worker_exits: 0,
            last_worker_code: 0,
            spawns_since_progress: 0,
            last_spawn_ns: 0,
            last_helper_alive: 0,
            last_published: 0,
            last_forwarded: 0,
            outstanding: [0; OUTSTANDING_CAP],
            outstanding_len: 0,
            received_at_spawn: 0,
            fail_armed: false,
            fail_reason: "",
            fail_quiet: 0,
            fail_forwarded: 0,
        }
    }
}

struct GlueCell(UnsafeCell<Glue>);

// SAFETY: single-owner global on the desktop thread, like `wm`'s own cell.
unsafe impl Sync for GlueCell {}

static GLUE: GlueCell = GlueCell(UnsafeCell::new(Glue::new()));

fn glue() -> &'static mut Glue {
    // SAFETY: see GlueCell; the only writer is the desktop thread.
    unsafe { &mut *GLUE.0.get() }
}

fn grant(id: RegionId, rights: Rights) -> HandleGrant {
    HandleGrant {
        kind: ObjectKind::Memory,
        object_id: id,
        rights,
    }
}

const RW: Rights = Rights::READ.union(Rights::WRITE);

/// Bring the transport up if it is not already: the regions, the projector and
/// the helper.
///
/// **Idempotent**: a call while it is up changes nothing and returns `true`, so
/// a window's open path can call it every time without leaking a region or a
/// helper. `false` means it could not come up — the caller carries on without a
/// transport; once every attempt is spent [`gave_up`](gave_up) turns true and
/// the window replaces the unanswered prompt's ellipsis with an error line.
///
/// This is what makes a launcher that closes and reopens the assistant work:
/// [`stop`](stop) takes the transport down, and the next open brings it back.
pub fn start_transport() -> bool {
    let g = glue();
    ensure_started(g)
}

/// The one start path: already up, given up, or worth one more attempt.
fn ensure_started(g: &mut Glue) -> bool {
    g.clock_failed = !clock_available();
    if g.helper_failed || g.clock_failed || g.projector_failed || g.projector_wait.expired()
        || g.helper_wait.expired()
    {
        return false;
    }
    if g.start.is_started() {
        return true;
    }
    if !g.start.begin() {
        return false;
    }
    let up = start(g);
    g.start.finish(up);
    if !up && g.start.gave_up() {
        // Set on the failed attempt itself, not on the next call: the window
        // only sees `gave_up()` once, and a prompt typed meanwhile must not
        // wait an extra tick for its error line.
        env::kprintln!(
            "[DESKTOP] assistant transport: giving up after {MAX_START_ATTEMPTS} attempts"
        );
    }
    up
}

/// Whether startup, projector exit, or helper exit is terminal, the clock is
/// unavailable, or a projector/helper readiness wait has expired.
/// A late zero-exit projector completion or helper heartbeat clears its own
/// timeout during service. Closing and reopening resets every failure and
/// starts a fresh transport.
///
/// The window uses this to replace a queued prompt's `ai> ...` with a visible
/// `err>` line: nothing will ever answer that prompt, and leaving the ellipsis
/// on screen is the one state the panel should not present as progress.
pub fn gave_up() -> bool {
    let g = glue();
    g.start.gave_up() || g.helper_failed || g.clock_failed || g.projector_failed
        || g.projector_wait.expired() || g.helper_wait.expired()
}

/// Why a prompt still owned by the window cannot be accepted now.
/// Read after [`service`], which drains buffered replies and observes recovery.
/// Accepted IDs are settled by the transport, not by the window's queue.
pub fn failure_reason() -> Option<&'static str> {
    if !gave_up() {
        return None;
    }
    let g = glue();
    Some(if g.helper_failed {
        recovery::HELPER_EXITED_REASON
    } else if g.clock_failed {
        CLOCK_UNAVAILABLE_REASON
    } else if g.projector_failed || g.projector_wait.expired() {
        recovery::PROJECTOR_STALLED_REASON
    } else if g.helper_wait.expired() {
        HELPER_NOT_READY_REASON
    } else {
        START_FAILED_REASON
    })
}

/// Queue `prompt` for the helper under `req_id`, the id the panel allocated.
///
/// Returns `false` when the request was not queued — the transport could not
/// come up, or the shuttle's request ring is full — and the caller keeps the
/// prompt and tries again on its next tick. Nothing waits.
pub fn submit(prompt: &str, req_id: u64) -> bool {
    let g = glue();
    if !ensure_started(g) {
        return false;
    }
    // Every accepted request must remain tracked until it completes or fails.
    // Refuse before publishing rather than evicting an unanswered request.
    if g.outstanding_len >= OUTSTANDING_CAP {
        g.refusals = g.refusals.saturating_add(1);
        return false;
    }
    // SAFETY: `region` is the pointer `start` initialised and nothing releases
    // it while `started` is true. The region is shared with the helper, so the
    // access goes through the raw, volatile half of the protocol.
    let queued = unsafe { llm_bridge::raw::submit(g.region, req_id, prompt, MAX_TOKENS, 0) };
    match queued {
        Ok(()) => {
            g.submitted = g.submitted.saturating_add(1);
            g.outstanding[g.outstanding_len] = req_id;
            g.outstanding_len += 1;
            true
        }
        Err(_) => {
            g.refusals = g.refusals.saturating_add(1);
            false
        }
    }
}

/// One tick of the transport: collect exited children, hand every chunk that
/// arrived to `apply`, start a worker when there is unanswered work, and settle
/// a failure that was armed earlier.
pub fn service<F: FnMut(LlmEvent<'_>)>(apply: &mut F) {
    let g = glue();
    if !g.start.is_started() {
        return;
    }
    // One volatile snapshot of the header per tick: every decision below reads
    // the helper's fields from it, never from a value cached earlier.
    // SAFETY: see `submit`.
    let header = unsafe { llm_bridge::raw::header(g.region) };
    g.last_helper_alive = header.helper_alive;
    g.last_published = header.requests_published;
    g.last_forwarded = header.responses_forwarded;

    let worker_exit = reap_children(g);
    drain(g, apply);
    // Preserve terminal replies already in the shuttle. Nothing else can arrive
    // from a reaped helper, so fail the remaining requests on this same tick.
    if let Some(failed) = recovery::fail_if_dead(
        g.helper_failed,
        &mut g.outstanding,
        &mut g.outstanding_len,
        |req_id, reason| apply(LlmEvent::Error { req_id, reason }),
    ) {
        g.completed = g.completed.saturating_add(failed as u64);
        g.fail_armed = false;
        g.spawns_since_progress = 0;
        return;
    }
    // clock_ns_now returns zero when calibration failed, which is different
    // from a valid calibrated sample of zero. Refuse to wait without a clock,
    // even if the projector finished: worker respawn deadlines need it too.
    g.clock_failed = !clock_available();
    if g.clock_failed {
        fail_outstanding(g, apply, CLOCK_UNAVAILABLE_REASON);
        g.projector_wait = recovery::ProjectorWait::new();
        g.helper_wait = recovery::ProjectorWait::new();
        g.fail_armed = false;
        return;
    }
    if g.projector_failed {
        fail_outstanding(g, apply, recovery::PROJECTOR_STALLED_REASON);
        g.projector_wait = recovery::ProjectorWait::new();
        g.helper_wait = recovery::ProjectorWait::new();
        g.fail_armed = false;
        return;
    }
    // Measure only accepted-request waiting, independently of service rate.
    // Reaping above observes late completion before this timer can fail IDs;
    // expiry retains ownership and clears automatically once completion arrives.
    if let Some(failed) = g.projector_wait.service(
        env::syscall::clock_ns_now(),
        g.projector_done,
        &mut g.outstanding,
        &mut g.outstanding_len,
        |req_id, reason| apply(LlmEvent::Error { req_id, reason }),
    ) {
        g.completed = g.completed.saturating_add(failed as u64);
        g.fail_armed = false;
        g.spawns_since_progress = 0;
        return;
    }
    // Opening the helper's request publisher is also a startup prerequisite.
    // Like projector init, it maps shared memory and opens bus endpoints, with
    // no model load or external I/O. Use the same 30-second accepted-request
    // budget, in clock_ns_now nanoseconds; a live process is not readiness.
    // Draining above preserves buffered successes, and a late first heartbeat
    // clears expiry so fresh requests can proceed without reopening the panel.
    if let Some(failed) = g.helper_wait.service(
        env::syscall::clock_ns_now(),
        header.helper_alive != 0,
        &mut g.outstanding,
        &mut g.outstanding_len,
        |req_id, _| apply(LlmEvent::Error { req_id, reason: HELPER_NOT_READY_REASON }),
    ) {
        g.completed = g.completed.saturating_add(failed as u64);
        g.fail_armed = false;
        g.spawns_since_progress = 0;
        return;
    }
    // A worker that exited badly without delivering anything has probably
    // answered nothing — but the reply may still be in the helper's hold buffer
    // or on the bus ring, and failing now would make the panel drop the real
    // reply when it lands. So this only *arms* the failure; `settle_failure`
    // fires it once the bridge has been quiet.
    if let Some(code) = worker_exit {
        if code != 0 && g.received == g.received_at_spawn {
            arm_failure(g, "the model could not answer this request");
        }
    }
    if supervise(g, &header) {
        arm_failure(g, "no worker could answer this request");
    }
    settle_failure(g, apply);
}

/// A zero TSC frequency is an explicit failed/unavailable calibration, not a
/// usable zero timestamp. Check the same source used by clock_ns_now.
fn clock_available() -> bool {
    env::arch::x86_64::apic::tsc_hz() != 0
}

/// Arm a failure without firing it: the helper may still be holding a chunk for
/// a request whose worker has already gone.
fn arm_failure(g: &mut Glue, reason: &'static str) {
    if g.fail_armed || g.outstanding_len == 0 {
        return;
    }
    g.fail_armed = true;
    g.fail_reason = reason;
    g.fail_quiet = 0;
    g.fail_forwarded = g.last_forwarded;
}

/// Fire an armed failure only once the helper has had its turn and the bridge
/// has stayed empty with nothing new forwarded.
///
/// The caller steps the scheduler before this tick (`session::step_scheduler`
/// does it for the desktop; the guest check does it for itself), so the helper
/// has run since the worker died and a chunk it was holding has had its chance
/// to reach the bridge. The failure fires after `FAIL_QUIET_TICKS` consecutive
/// ticks in which a drain took nothing and `responses_forwarded` did not move.
fn settle_failure<F: FnMut(LlmEvent<'_>)>(g: &mut Glue, apply: &mut F) {
    if !g.fail_armed {
        return;
    }
    // SAFETY: see `submit`.
    let forwarded = unsafe { llm_bridge::raw::header(g.region) }.responses_forwarded;
    let took = drain(g, apply);
    if !g.fail_armed {
        return;
    }
    if took == 0 && forwarded == g.fail_forwarded {
        g.fail_quiet = g.fail_quiet.saturating_add(1);
    } else {
        g.fail_quiet = 0;
        g.fail_forwarded = forwarded;
    }
    if g.fail_quiet >= FAIL_QUIET_TICKS {
        let reason = g.fail_reason;
        g.fail_armed = false;
        fail_outstanding(g, apply, reason);
    }
}

/// The counters.
pub fn stats() -> BridgeStats {
    let g = glue();
    BridgeStats {
        started: g.start.is_started(),
        submitted: g.submitted,
        completed: g.completed,
        received: g.received,
        refusals: g.refusals,
        bad_status: g.bad_status,
        worker_spawns: g.worker_spawns,
        worker_exits: g.worker_exits,
        last_worker_code: g.last_worker_code,
        helper_alive: g.last_helper_alive,
        requests_published: g.last_published,
        responses_forwarded: g.last_forwarded,
    }
}

/// Ask the helper to exit, stop the worker, and release every region. Safe to
/// call when the transport never started.
pub fn stop() {
    let g = glue();
    if g.start.is_started() {
        // SAFETY: see `submit`; the helper reads `stop` every loop, and this
        // store has to be volatile to be guaranteed to reach it.
        unsafe { llm_bridge::raw::set_stop(g.region, true) };
        for pid in [g.helper_pid, g.worker_pid, g.projector_pid] {
            if pid != 0 {
                let _ = proc::terminate(pid, 0);
                let _ = proc::wait(pid);
            }
        }
        for id in g.regions {
            if id != 0 {
                let _ = shared_channel::release_handle_ref(id);
            }
        }
    }
    *g = Glue::new();
}

/// Create the regions, initialise the shuttle, and spawn the projector and the
/// helper. Every failure releases what it created and returns `false`.
fn start(g: &mut Glue) -> bool {
    for binary in ["world_projector", "llm_bridge", "m2_llm_worker"] {
        if env::embedded::find(binary).is_none() {
            env::kprintln!(
                "[DESKTOP] assistant transport: {binary} is not embedded in this build"
            );
            return false;
        }
    }

    let pages = [
        PAYLOAD_PAGES,
        PAYLOAD_PAGES,
        TAIL_PAGES,
        PAYLOAD_PAGES,
        TAIL_PAGES,
        PAYLOAD_PAGES,
        TAIL_PAGES,
        llm_bridge::REGION_PAGES,
    ];
    let mut ids = [0u64; REGIONS];
    for (slot, pages) in ids.iter_mut().zip(pages) {
        match shared_channel::create(pages) {
            Ok(id) => *slot = id,
            Err(e) => {
                release(&ids);
                env::kprintln!("[DESKTOP] assistant transport: region refused: {e}");
                return false;
            }
        }
    }
    let Some(base) = shared_channel::phys_base(ids[BRIDGE]) else {
        release(&ids);
        env::kprintln!("[DESKTOP] assistant transport: the bridge region has no mapping");
        return false;
    };
    let region = base as *mut BridgeRegion;
    // SAFETY: a freshly created region is at least `REGION_PAGES` long and
    // page aligned, and nothing else has a pointer to it yet — the helper does
    // not exist, so this is the one place a plain store is enough.
    unsafe { llm_bridge::init(&mut *region) };

    // The context topics the worker reads: the projector initialises all three
    // and exits, so a worker spawned later finds them ready.
    let context = [
        grant(ids[NOW], RW),
        grant(ids[DELTA_DATA], RW),
        grant(ids[DELTA_TAIL], RW),
    ];
    let projector =
        match proc::spawn_with_grants("world_projector", &["init", "$0", "$1", "$2"], &context) {
            Ok((pid, _)) => pid,
            Err(e) => {
                release(&ids);
                env::kprintln!("[DESKTOP] assistant transport: projector refused: {e}");
                return false;
            }
        };

    // The helper publishes `agent/llm/request` and subscribes to
    // `agent/llm/response`: read-write on both halves of the request topic and
    // on the response tail, read-only on the response payload.
    //
    // BestEffort, like the worker, and for a reason the first guest run found:
    // the scheduler picks the strictly highest class that is runnable, so a
    // `Normal` helper — an infinite loop that only ever yields — would starve a
    // `BestEffort` worker for as long as the desktop is up. Same class, FIFO
    // within it, and all of the assistant's traffic stays out of `Normal`/`Rt`.
    let helper_grants = [
        grant(ids[REQ_DATA], RW),
        grant(ids[REQ_TAIL], RW),
        grant(ids[RESP_DATA], Rights::READ),
        grant(ids[RESP_TAIL], RW),
        grant(ids[BRIDGE], RW),
    ];
    let helper = match proc::spawn_with_grants_quotas_and_class(
        "llm_bridge",
        &["run", "$0", "$1", "$2", "$3", "$4"],
        &helper_grants,
        None,
        proc::SchedClass::BestEffort,
        shm_model::ResourceQuotas::best_effort_default(),
    ) {
        Ok((pid, _)) => pid,
        Err(e) => {
            let _ = proc::terminate(projector, 0);
            let _ = proc::wait(projector);
            release(&ids);
            env::kprintln!("[DESKTOP] assistant transport: helper refused: {e}");
            return false;
        }
    };

    g.region = region;
    g.regions = ids;
    g.projector_pid = projector;
    g.helper_pid = helper;
    env::kprintln!(
        "[DESKTOP] assistant transport up: helper={} projector={} bridge={}B",
        helper,
        projector,
        llm_bridge::REGION_BYTES
    );
    true
}

fn release(ids: &[RegionId; REGIONS]) {
    for id in ids {
        if *id != 0 {
            let _ = shared_channel::release_handle_ref(*id);
        }
    }
}

/// Collect a child that has exited. `proc::reap` is the non-blocking half of
/// `proc::wait`: it returns `None` and touches nothing while the process is
/// still running.
fn reap_children(g: &mut Glue) -> Option<i64> {
    recovery::reap_helper(&mut g.helper_pid, &mut g.helper_failed, proc::reap);
    if g.projector_pid != 0 {
        if let Some(code) = proc::reap(g.projector_pid) {
            g.projector_pid = 0;
            if code == 0 {
                g.projector_done = true;
            } else {
                g.projector_failed = true;
                env::kprintln!("[DESKTOP] assistant transport: projector exited with {code}");
            }
        }
    }
    if g.worker_pid != 0 {
        if let Some(code) = proc::reap(g.worker_pid) {
            g.worker_pid = 0;
            g.worker_exits = g.worker_exits.saturating_add(1);
            g.last_worker_code = code;
            return Some(code);
        }
    }
    None
}

/// Remove a finished request exactly once; false means a stale/unknown reply.
fn forget(g: &mut Glue, req_id: u64) -> bool {
    for index in 0..g.outstanding_len {
        if g.outstanding[index] == req_id {
            g.outstanding
                .copy_within(index + 1..g.outstanding_len, index);
            g.outstanding_len -= 1;
            return true;
        }
    }
    false
}

/// Tell the panel every request that will never be answered, so a message the
/// model cannot serve shows `err>` instead of streaming `...` for ever.
fn fail_outstanding<F: FnMut(LlmEvent<'_>)>(g: &mut Glue, apply: &mut F, reason: &'static str) {
    for index in 0..g.outstanding_len {
        let req_id = g.outstanding[index];
        let _ = apply(LlmEvent::Error { req_id, reason });
        g.completed = g.completed.saturating_add(1);
    }
    g.outstanding_len = 0;
    g.spawns_since_progress = 0;
}

/// Hand every chunk on the response ring to `apply`. Bounded by the ring's own
/// slot count, so a helper that keeps publishing cannot hold the session loop.
/// Returns how many chunks it took.
fn drain<F: FnMut(LlmEvent<'_>)>(g: &mut Glue, apply: &mut F) -> u32 {
    let mut text = [0u8; TEXT_CAP];
    let mut budget = llm_bridge::RESP_SLOTS;
    let mut took = 0u32;
    while budget > 0 {
        // SAFETY: see `submit`; the raw half of the protocol, because the
        // helper writes this ring from another CPU.
        let Some(response) = (unsafe { llm_bridge::raw::poll_response(g.region) }) else {
            break;
        };
        budget -= 1;
        took = took.saturating_add(1);
        // A timed-out request can still be on the bus. Remove each terminal
        // ID once, before emitting its event or changing completion/progress
        // counters; stale replies must not hide fresh outstanding work.
        if matches!(
            response.status,
            STATUS_DONE | STATUS_ERROR | STATUS_ABORTED | STATUS_PROMPT_TOO_LONG
        ) {
            if !forget(g, response.req_id) {
                continue;
            }
        } else if !g.outstanding[..g.outstanding_len].contains(&response.req_id) {
            continue;
        }
        g.received = g.received.saturating_add(1);
        g.spawns_since_progress = 0;
        // A real chunk means the armed failure is no longer certain.
        g.fail_quiet = 0;
        let len = sanitize(llm_bridge::response_text(&response), &mut text);
        let body = core::str::from_utf8(&text[..len]).unwrap_or("");
        match response.status {
            STATUS_RUNNING => {
                let _ = apply(LlmEvent::Chunk {
                    req_id: response.req_id,
                    chunk_index: response.chunk_index,
                    text: body,
                });
            }
            STATUS_DONE => {
                if !body.is_empty() {
                    let _ = apply(LlmEvent::Chunk {
                        req_id: response.req_id,
                        chunk_index: response.chunk_index,
                        text: body,
                    });
                }
                let _ = apply(LlmEvent::Done {
                    req_id: response.req_id,
                    tokens: response.tokens,
                });
                g.completed = g.completed.saturating_add(1);
            }
            STATUS_ERROR => {
                let reason = if body.is_empty() {
                    "(the model reported an error)"
                } else {
                    body
                };
                let _ = apply(LlmEvent::Error {
                    req_id: response.req_id,
                    reason,
                });
                g.completed = g.completed.saturating_add(1);
            }
            STATUS_ABORTED => {
                let _ = apply(LlmEvent::Aborted {
                    req_id: response.req_id,
                });
                g.completed = g.completed.saturating_add(1);
            }
            STATUS_PROMPT_TOO_LONG => {
                // A refusal with a reason, not a transport failure: show the
                // worker's own text ("prompt too long: N tokens, M fit") in the
                // transcript and complete the request so the panel stops
                // waiting on it.
                let reason = if body.is_empty() {
                    "prompt too long for the model's context"
                } else {
                    body
                };
                let _ = apply(LlmEvent::Error {
                    req_id: response.req_id,
                    reason,
                });
                g.completed = g.completed.saturating_add(1);
            }
            _ => {
                // A status this build does not know is counted, not guessed at.
                g.bad_status = g.bad_status.saturating_add(1);
            }
        }
    }
    if g.outstanding_len == 0 {
        g.fail_armed = false;
        g.fail_quiet = 0;
    }
    took
}

/// Start a worker when a request has been queued and nothing is answering.
///
/// The worker reads the context topics and the request ring, so it may only
/// start once the projector has initialised the first and the helper has opened
/// the second — which is what `helper_alive != 0` proves, since the helper
/// bumps that counter only after its publisher is open.
///
/// Returns `true` when worker retries are exhausted, so the caller arms the
/// failure. A reaped helper is terminal even before its first heartbeat;
/// `service` fails its requests directly, and no new worker is spawned.
fn supervise(g: &mut Glue, header: &BridgeHeader) -> bool {
    if g.helper_failed || g.clock_failed || g.projector_failed || g.projector_wait.expired()
        || g.helper_wait.expired() || g.fail_armed
    {
        return false;
    }
    if g.worker_pid != 0 || !g.projector_done {
        return false;
    }
    if g.submitted.saturating_sub(g.completed) == 0 {
        return false;
    }
    if header.helper_alive == 0 {
        return false;
    }
    if g.spawns_since_progress >= MAX_IDLE_SPAWNS {
        return true;
    }
    let now = env::syscall::clock_ns_now();
    if now.saturating_sub(g.last_spawn_ns) < RESPAWN_GAP_NS {
        return false;
    }

    let ids = g.regions;
    let grants = [
        grant(ids[NOW], Rights::READ),
        grant(ids[DELTA_DATA], Rights::READ),
        grant(ids[DELTA_TAIL], RW),
        grant(ids[REQ_DATA], Rights::READ),
        grant(ids[REQ_TAIL], RW),
        grant(ids[RESP_DATA], RW),
        grant(ids[RESP_TAIL], RW),
    ];
    let args = ["par", "$0", "$1", "$2", "$3", "$4", "$5", "$6"];
    g.spawns_since_progress = g.spawns_since_progress.saturating_add(1);
    g.last_spawn_ns = now;
    g.received_at_spawn = g.received;
    let spawned = proc::spawn_with_grants_quotas_and_class(
        "m2_llm_worker",
        &args,
        &grants,
        None,
        proc::SchedClass::BestEffort,
        shm_model::ResourceQuotas::best_effort_default(),
    );
    match spawned {
        Ok((pid, _)) => {
            g.worker_pid = pid;
            if g.worker_spawns == 0 {
                env::kprintln!("[DESKTOP] assistant par model=tiny-m2 mode=demo vocab=4");
            }
            g.worker_spawns = g.worker_spawns.saturating_add(1);
        }
        Err(e) => {
            env::kprintln!("[DESKTOP] assistant worker refused: {e}");
        }
    }
    false
}

/// Copy `bytes` into `out` as text the panel can show, replacing any byte that
/// is not part of a valid UTF-8 sequence with `?`. Returns the byte length,
/// always on a character boundary even when `out` filled up mid-character.
fn sanitize(bytes: &[u8], out: &mut [u8; TEXT_CAP]) -> usize {
    let mut n = 0usize;
    let mut i = 0usize;
    while i < bytes.len() && n < TEXT_CAP {
        match core::str::from_utf8(&bytes[i..]) {
            Ok(_) => {
                let take = (bytes.len() - i).min(TEXT_CAP - n);
                out[n..n + take].copy_from_slice(&bytes[i..i + take]);
                n += take;
                i = bytes.len();
            }
            Err(e) => {
                let valid = e.valid_up_to();
                if valid == 0 {
                    out[n] = b'?';
                    n += 1;
                    i += 1;
                } else {
                    let take = valid.min(TEXT_CAP - n);
                    out[n..n + take].copy_from_slice(&bytes[i..i + take]);
                    n += take;
                    i += take;
                }
            }
        }
    }
    match core::str::from_utf8(&out[..n]) {
        Ok(_) => n,
        Err(e) => e.valid_up_to(),
    }
}
