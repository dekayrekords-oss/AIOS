//! Host contract for the actual single-owner supervisor, handle table and queues.
//! Only the process table, address-space lease and scheduler callbacks below are
//! stand-ins. No syscalls, guest, page tables or physical devices run here.
extern crate alloc;

#[macro_export]
macro_rules! kprintln {
    ($($arg:tt)*) => {{ let _ = format_args!($($arg)*); }};
}

#[path = "../../kernel/src/ipc.rs"]
pub mod ipc;
#[path = "../../kernel/src/ipc_lifetime.rs"]
pub mod ipc_lifetime;
#[path = "../../kernel/src/svcmgr.rs"]
pub mod svcmgr;
#[path = "../../kernel/src/svcmgr_model.rs"]
pub mod svcmgr_model;
#[path = "../../kernel/src/waitq_model.rs"]
pub mod waitq_model;
#[path = "../../kernel/src/mm/shm_model.rs"]
pub mod shm_model;

#[path = "../../xtask/src/ipc_lifetime_tests.rs"]
mod prior_lifetime;
#[path = "../../xtask/src/svcmgr_tests.rs"]
mod prior_restart;
#[path = "../../xtask/src/waitq_tests.rs"]
mod prior_wait;

use ipc::{Handle, HandleTable, ObjectKind, Rights};
use shm_model::{ResourceQuotas, ResourceUsage, SHM_PINNED, ShmFrameUsage, ShmProt};
use svcmgr::{GrantSpec, ServiceSpec, State};
use svcmgr_model::{ReplyWindow, ServiceStatus};
use std::sync::Mutex;

// All tests touching either production global hold this guard for their
// entire lifetime, even if the caller forgets the one-test-thread runner.
static OWNER: Mutex<()> = Mutex::new(());

pub mod proc {
    use super::*;
    use ServiceStatus::*;

    pub struct SchedGuard;
    pub fn lock_sched_pub() -> SchedGuard { SchedGuard }
    pub fn wake_object_port_closed_locked(_: &mut SchedGuard, _: u64) {}
    pub fn wake_object_locked(_: &mut SchedGuard, _: u64, _: u64, _: &[u8]) -> bool { false }

    pub struct HandleGrant {
        pub kind: ObjectKind,
        pub rights: Rights,
        pub object_id: u64,
    }

    pub struct Slot {
        pub key: u64,
        pub status: ServiceStatus,
        pub table: HandleTable,
        pub holds: Vec<u64>,
        pub mapped: ShmFrameUsage,
        pub busy: bool,
        pub refuse_stop: bool,
        pub epoch: u16,
    }
    impl Slot {
        fn new() -> Self {
            Self {
                key: 0, status: Retired, table: HandleTable::new(), holds: vec![],
                mapped: ShmFrameUsage::EMPTY, busy: false, refuse_stop: false, epoch: 0,
            }
        }
    }

    static SLOTS: Mutex<Vec<Slot>> = Mutex::new(Vec::new());

    pub fn slot<T>(pid: u16, f: impl FnOnce(&mut Slot) -> T) -> T {
        let mut slots = SLOTS.lock().unwrap();
        f(&mut slots[pid as usize - 1])
    }
    pub fn clean() {
        let slots = SLOTS.lock().unwrap();
        for s in slots.iter() {
            assert_eq!(s.status, Retired);
            assert_eq!(s.table.count(), 0);
            assert!(s.holds.is_empty());
            assert_eq!(s.mapped, ShmFrameUsage::EMPTY);
        }
    }
    pub fn handles_naming_port(port: u64) -> usize {
        SLOTS.lock().unwrap().iter()
            .map(|s| s.holds.iter().filter(|&&p| p == port).count()).sum()
    }
    pub fn pid_pack_locked(_: &mut SchedGuard, pid: u16) -> u64 {
        SLOTS.lock().unwrap().iter()
            .find(|s| s.key as u16 == pid && s.status != Retired)
            .map(|s| s.key).unwrap_or(u64::MAX)
    }

    pub fn spawn_service(
        program: &str, args: &[&str], grants: &[HandleGrant],
    ) -> Result<(u64, Vec<Handle>), &'static str> {
        if program == "refuse" { return Err("image unavailable"); }
        let mut slots = SLOTS.lock().unwrap();
        let index = slots.iter().position(|s| s.status == Retired).unwrap_or(slots.len());
        if index >= svcmgr::MAX_SERVICES { return Err("process table full"); }
        if index == slots.len() { slots.push(Slot::new()); }
        let s = &mut slots[index];
        let next = (s.key >> 32).checked_add(1).unwrap();
        assert!(next <= u32::MAX as u64);
        let key = next << 32 | (index as u64 + 1);
        assert_eq!(s.table.count(), 0);
        let mut handles = vec![];
        for g in grants {
            let name = s.table.allocate_with_object(g.kind, g.object_id, g.rights);
            if name.is_none() || (g.kind == ObjectKind::Port && ipc::port_pin(g.object_id).is_err()) {
                for p in s.holds.drain(..) { ipc::port_unpin(p); }
                s.table.retire_entries();
                return Err("grant refused");
            }
            if g.kind == ObjectKind::Port { s.holds.push(g.object_id); }
            handles.push(name.unwrap());
        }
        s.key = key;
        s.status = Alive;
        s.epoch = args[0].parse().unwrap();
        s.busy = false;
        s.refuse_stop = false;
        Ok((key, handles))
    }
    pub fn service_status(key: u64) -> ServiceStatus {
        slot(key as u16, |s| if key == s.key { s.status } else { Retired })
    }
    pub fn stop_service(key: u64) {
        slot(key as u16, |s| {
            if s.key == key && !s.refuse_stop && s.status == Alive { s.status = Dead; }
        });
    }
    pub fn reap_service(key: u64) {
        slot(key as u16, |s| {
            if s.key != key || s.status != Dead || s.busy { return; }
            s.table.retire_entries();
            for p in s.holds.drain(..) { ipc::port_unpin(p); }
            s.status = if s.mapped.pages > 0 { Pending } else { Retired };
        });
    }
    pub fn lease(key: u64, h: Handle, pages: u64, prot: ShmProt) -> bool {
        slot(key as u16, |s| {
            if s.key != key || s.status != Alive || pages == 0 { return false; }
            let Ok(entry) = s.table.get(h, Rights::READ) else { return false };
            if entry.kind != ObjectKind::Memory ||
                !shm_model::rights_allow_prot(entry.rights.bits(), prot) { return false; }
            let q = ResourceQuotas {
                max_shm_pages: 4, max_pinned_pages: 4, ..ResourceQuotas::normal_default()
            };
            s.mapped.reserve(q, ResourceUsage::default(), pages, SHM_PINNED, 4096, 1024).is_ok()
        })
    }
    pub fn release(key: u64, pages: u64) -> bool {
        slot(key as u16, |s| {
            if s.key != key || pages == 0 || s.mapped.pages < pages { return false; }
            s.mapped.release(pages, true);
            if s.mapped.pages == 0 && s.status == Pending { s.status = Retired; }
            true
        })
    }
}

fn port_grant(p: u64) -> GrantSpec {
    GrantSpec { kind: ObjectKind::Port, object_id: p, rights: Rights::WRITE }
}

fn spec(name: &str, ports: &[u64], cap: u32) -> ServiceSpec {
    ServiceSpec {
        name: name.into(), program: "worker".into(), args: vec!["{epoch}".into()],
        grants: ports.iter().copied().map(port_grant).collect(), max_restarts: cap,
    }
}

fn install(name: &str, ports: &[u64], cap: u32) -> u64 {
    svcmgr::register(spec(name, ports, cap)).unwrap();
    let pid = svcmgr::start(name).unwrap();
    let key = svcmgr::owner_of(name).unwrap();
    assert_eq!(pid, key as u16);
    key
}

fn finish(name: &str) {
    svcmgr::stop(name).unwrap();
    svcmgr::stop(name).unwrap();
    assert_eq!(svcmgr::poll(name), Ok(State::Stopped));
    assert_eq!(svcmgr::owner_of(name), None);
    assert!(svcmgr::handles_of(name).is_empty());
    svcmgr::unregister(name).unwrap();
    assert!(svcmgr::unregister(name).is_err());
}

fn drained(initial: (usize, usize, u64, u64)) {
    proc::clean();
    let (live, _, made, freed) = ipc::port_stats();
    assert_eq!(live, initial.0);
    assert_eq!(made - initial.2, freed - initial.3);
    assert_eq!(ipc::ipc_state().counts(0), None);
}

#[test]
fn three_supervised_workers_drain_after_a_thousand_joint_restarts() {
    let _guard = OWNER.lock().unwrap();
    let initial = ipc::port_stats();
    let p = ipc::port_create_with_capacity(3);
    let names = ["vision", "planning", "control"];
    let mut keys = names.map(|n| install(n, &[p], 1000));
    for cycle in 1..=1000 {
        for (i, name) in names.iter().enumerate() {
            let old = keys[i];
            let pid = old as u16;
            let first = svcmgr::handles_of(name)[0];
            assert_eq!(ipc::port_counts_full(p), Some((6, 0, 0)));
            assert_eq!(ipc::port_refcount(p), 3);
            proc::stop_service(old);
            assert!(svcmgr::handles_of(name).is_empty());
            assert_eq!(svcmgr::poll(name), Ok(State::Running));
            assert_eq!(svcmgr::restarts_of(name), Some(cycle));
            let fresh = svcmgr::owner_of(name).unwrap();
            let second = svcmgr::handles_of(name)[0];
            assert_eq!(fresh as u16, pid);
            assert!(fresh > old && HandleTable::same_slot(first, second));
            assert!(ipc::handle_generation(second) > ipc::handle_generation(first));
            proc::slot(pid, |s| {
                assert_eq!(s.epoch, (cycle + 1) as u16);
                assert!(s.table.get(first, Rights::WRITE).is_err());
                assert!(s.table.close(first).is_err());
                assert_eq!(s.table.get(second, Rights::WRITE).unwrap().object_id, p);
                assert!(s.table.get(second, Rights::READ).is_err());
                assert_eq!(s.table.count(), 1);
            });
            keys[i] = fresh;
        }
    }
    for (i, name) in names.iter().enumerate() {
        proc::stop_service(keys[i]);
        assert_eq!(svcmgr::poll(name), Ok(State::Failed));
        assert_eq!(svcmgr::restarts_of(name), Some(1000));
        assert!(svcmgr::handles_of(name).is_empty());
        finish(name);
    }
    assert!(!ipc::port_exists(p));
    drained(initial);
}

#[test]
fn supervisor_waits_for_reap_and_for_last_mapping_without_spending_budget() {
    let _guard = OWNER.lock().unwrap();
    let initial = ipc::port_stats();
    let port = ipc::port_create();
    let name = "memory";
    let mut setup = spec(name, &[port], 1);
    setup.grants.push(GrantSpec { kind: ObjectKind::Memory, object_id: 25, rights: Rights::READ });
    svcmgr::register(setup).unwrap();
    let pid = svcmgr::start(name).unwrap();
    let key = svcmgr::owner_of(name).unwrap();
    let h = svcmgr::handles_of(name);
    let ro = ShmProt::ReadOnly;
    assert!(!proc::lease(key, h[0], 1, ro));
    assert!(!proc::lease(key, h[1], 1, ShmProt::ReadWrite));
    assert!(proc::lease(key, h[1], 3, ro));
    assert!(!proc::lease(key, h[1], 2, ro));
    assert!(!proc::lease(key, h[1], u64::MAX, ro));
    assert!(proc::lease(key, h[1], 1, ro));
    proc::slot(pid, |s| {
        assert_eq!((s.mapped.pages, s.mapped.pinned_pages), (4, 4));
        s.busy = true;
    });
    proc::stop_service(key);
    for _ in 0..3 {
        assert!(svcmgr::poll(name).is_err());
        assert_eq!(svcmgr::epoch_of(name), Some(1));
        assert_eq!(svcmgr::restarts_of(name), Some(0));
        assert!(svcmgr::handles_of(name).is_empty());
        assert!(svcmgr::unregister(name).is_err());
        assert!(svcmgr::start(name).is_err());
        assert_eq!(ipc::port_counts_full(port), Some((2, 0, 0)));
    }
    proc::slot(pid, |s| s.busy = false);
    assert!(svcmgr::poll(name).is_err());
    assert_eq!(proc::service_status(key), ServiceStatus::Pending);
    assert_eq!(ipc::port_counts_full(port), Some((1, 0, 0)));
    assert!(!proc::release(key, 5));
    assert!(proc::release(key, 3));
    assert!(svcmgr::poll(name).is_err());
    assert!(proc::release(key, 1));
    assert_eq!(svcmgr::poll(name), Ok(State::Running));
    let replacement = svcmgr::owner_of(name).unwrap();
    let next = svcmgr::handles_of(name)[1];
    assert_eq!(svcmgr::epoch_of(name), Some(2));
    assert!(!proc::lease(replacement, h[1], 1, ro));
    assert!(!proc::lease(key, next, 1, ro));
    assert!(proc::lease(replacement, next, 1, ro));
    assert!(!proc::release(key, 1));
    assert!(proc::release(replacement, 1));
    assert!(!proc::release(replacement, 1));
    finish(name);
    drained(initial);
}

#[test]
fn failed_stop_remains_a_stop_even_if_the_next_poll_reaps() {
    let _guard = OWNER.lock().unwrap();
    let initial = ipc::port_stats();
    let p = ipc::port_create();
    let key = install("stop", &[p], 10);
    let pid = key as u16;
    proc::slot(pid, |s| s.refuse_stop = true);
    assert!(svcmgr::stop("stop").is_err());
    assert_eq!(svcmgr::owner_of("stop"), None);
    assert!(svcmgr::handles_of("stop").is_empty());
    assert!(svcmgr::start("stop").is_err());
    assert!(svcmgr::unregister("stop").is_err());
    proc::slot(pid, |s| { s.refuse_stop = false; s.busy = true; });
    assert!(svcmgr::poll("stop").is_err());
    assert_eq!(proc::service_status(key), ServiceStatus::Dead);
    proc::slot(pid, |s| s.busy = false);
    assert_eq!(svcmgr::poll("stop"), Ok(State::Stopped));
    assert_eq!(svcmgr::restarts_of("stop"), Some(0));
    assert_eq!(svcmgr::epoch_of("stop"), Some(1));
    assert_eq!(ipc::port_counts_full(p), Some((1, 0, 0)));
    finish("stop");
    drained(initial);
}

#[test]
fn external_reap_then_foreign_pid_reuse_cannot_redirect_stop_or_poll() {
    let _guard = OWNER.lock().unwrap();
    let initial = ipc::port_stats();
    for request_stop in [true, false] {
        let p = ipc::port_create();
        let old = install("managed", &[p], 2);
        proc::stop_service(old);
        proc::reap_service(old);
        let foreign = install("other", &[p], 0);
        assert_eq!(old as u16, foreign as u16);
        assert_ne!(old, foreign);
        assert!(svcmgr::pid_of("managed").is_none());
        assert!(svcmgr::handles_of("managed").is_empty());
        if request_stop {
            svcmgr::stop("managed").unwrap();
        } else {
            assert_eq!(svcmgr::poll("managed"), Ok(State::Running));
            assert_ne!(svcmgr::pid_of("managed"), Some(foreign as u16));
        }
        finish("managed");
        assert_eq!(proc::service_status(foreign), ServiceStatus::Alive);
        assert_eq!(svcmgr::owner_of("other"), Some(foreign));
        assert_eq!(ipc::port_counts_full(p), Some((2, 0, 0)));
        finish("other");
    }
    drained(initial);
}

fn receive(window: &mut ReplyWindow, m: &ipc::Message) -> bool {
    window.accept(svcmgr::owner_of("reply"), m.sender_id, &m.data)
}

#[test]
fn authenticated_queue_header_beats_payload_after_pid_and_request_reuse() {
    let _guard = OWNER.lock().unwrap();
    let initial = ipc::port_stats();
    let p = ipc::port_create_with_capacity(2);
    let old = install("reply", &[p], 1);
    let other = install("second", &[p], 0);
    let mut window = ReplyWindow::default();
    for invalid in [None, Some(0), Some(1), Some(1 << 32), Some(1 << 32 | 0x10001)] {
        assert_eq!(window.begin(invalid), None);
    }
    let n = window.begin(Some(old)).unwrap();
    assert!(window.begin(Some(old)).is_none());
    let mut body = n.to_le_bytes().to_vec();
    body.extend(old.to_le_bytes());
    ipc::port_send(p, other as u16, &body).unwrap();
    ipc::port_send(p, old as u16, &body).unwrap();
    let forged = ipc::port_recv(p).unwrap();
    assert_eq!(forged.sender_id, other);
    assert!(!receive(&mut window, &forged));
    proc::stop_service(old);
    assert_eq!(svcmgr::poll("reply"), Ok(State::Running));
    let current = svcmgr::owner_of("reply").unwrap();
    let late = ipc::port_recv(p).unwrap();
    assert_eq!(late.sender_id, old);
    assert_eq!(late.sender, current as u16);
    assert!(!receive(&mut window, &late));
    window.cancel();
    // Even a fresh client expecting request one cannot consume that old packet.
    let mut same_nonce = ReplyWindow::default();
    assert_eq!(same_nonce.begin(Some(current)), Some(n));
    assert!(!receive(&mut same_nonce, &late));
    let second = window.begin(Some(current)).unwrap();
    assert_ne!(n, second);
    for bytes in [&body[..], &[0; 7][..]] {
        ipc::port_send(p, current as u16, bytes).unwrap();
        assert!(!receive(&mut window, &ipc::port_recv(p).unwrap()));
    }
    ipc::port_send(p, current as u16, &second.to_le_bytes()).unwrap();
    let valid = ipc::port_recv(p).unwrap();
    assert!(receive(&mut window, &valid));
    assert!(!receive(&mut window, &valid));
    let third = window.begin(Some(current)).unwrap();
    assert!(third > second);
    window.cancel();
    assert!(!window.accept(Some(current), current, &third.to_le_bytes()));
    finish("reply");
    finish("second");
    drained(initial);
}

#[test]
fn exact_payload_and_queue_limits_preserve_oldest_message_and_last_waiter() {
    let _guard = OWNER.lock().unwrap();
    let initial = ipc::port_stats();
    let p = ipc::port_create_with_capacity(2);
    let key = install("bounded", &[p], 1);
    let pid = key as u16;
    assert_eq!(ipc::port_capacity(p), Ok(2));
    let payload = [0x5a; ipc::MAX_MSG_SIZE];
    let first = ipc::port_send(p, pid, &payload).unwrap();
    assert!(ipc::port_send(p, pid, &[1; ipc::MAX_MSG_SIZE + 1]).is_err());
    assert_eq!(ipc::port_pending_count(p), Ok(1));
    let second = ipc::port_send(p, pid, b"end").unwrap();
    assert!(ipc::port_send(p, pid, b"overflow").is_err());
    let mut sg = proc::lock_sched_pub();
    assert!(ipc::port_has_messages_locked(&mut sg, p));
    assert!(ipc::port_take_front_if_fits(p, ipc::MAX_MSG_SIZE - 1).is_none());
    assert_eq!(ipc::port_pending_count(p), Ok(2));
    let m = ipc::port_take_front_if_fits(p, ipc::MAX_MSG_SIZE).unwrap();
    assert_eq!((m.id, m.sender_id, m.data), (first, key, payload.to_vec()));
    assert_eq!(ipc::port_recv(p).unwrap().id, second);
    assert!(ipc::port_recv(p).is_none());
    for _ in 0..2 { ipc::ipc_state().begin_op(p).unwrap(); }
    ipc::port_op_becomes_waiter(p).unwrap();
    assert_eq!(ipc::port_counts_full(p), Some((2, 1, 1)));
    finish("bounded");
    assert_eq!(ipc::port_counts_full(p), Some((0, 1, 1)));
    assert!(!ipc::port_end_op(p));
    assert_eq!(ipc::port_counts_full(p), Some((0, 1, 0)));
    assert!(ipc::port_release_waiter(p));
    assert!(!ipc::port_exists(p));
    assert!(ipc::port_close(p).is_err());
    drained(initial);
}

#[test]
fn mapping_cancellation_cannot_wake_a_reused_task_or_another_space() {
    use waitq_model::{BucketQueue, WaitEntry, WaitKey, PAGE_SIZE};
    let mut q = BucketQueue::new();
    let base = 0x20000;
    let key = WaitKey::new(base + 8);
    let first = WaitEntry { key, tid: 17, gen: 1, cr3: 0x1000 };
    let other = WaitEntry { tid: 18, cr3: 0x2000, ..first };
    let beyond = WaitEntry { tid: 19, key: WaitKey::new(base + PAGE_SIZE), ..first };
    for item in [first, other, beyond] { assert!(q.push(item)); }
    let mut cancelled = vec![];
    assert_eq!(q.drain_cr3_phys_range(first.cr3, base, 1, |e| {
        cancelled.push(e); true
    }), 1);
    assert_eq!(cancelled, [first]);
    let replacement = WaitEntry { gen: 2, ..first };
    assert!(q.push(replacement));
    assert!(!q.remove_tid_gen(first.tid, first.gen));
    let mut waking = vec![];
    assert_eq!(q.pop_matching(key, 2, |e| { waking.push(e); true }), 2);
    assert_eq!(waking, [other, replacement]);
    assert!(q.remove_tid_gen(beyond.tid, beyond.gen));
    assert!(q.is_empty());
}

#[test]
fn handle_limit_and_failed_transfer_preserve_the_source() {
    let mut src = HandleTable::new();
    let mut dst = HandleTable::new();
    let r = Rights::READ;
    let h = src.allocate_with_object(ObjectKind::Memory, 9, r).unwrap();
    assert!(ipc::transfer(&mut src, h, &mut dst, Rights::WRITE).is_err());
    assert!(src.duplicate(h, Rights::ALL).is_err());
    assert!(src.get(h | (1 << 63), r).is_err());
    assert_eq!(dst.count(), 0);
    let names: Vec<_> = (0..ipc::MAX_HANDLES)
        .map(|_| dst.allocate(ObjectKind::Port, r).unwrap()).collect();
    assert!(dst.allocate(ObjectKind::Memory, r).is_none());
    assert!(ipc::transfer(&mut src, h, &mut dst, r).is_err());
    assert_eq!(src.get(h, r).unwrap().object_id, 9);
    dst.close(names[0]).unwrap();
    assert!(dst.close(names[0]).is_err());
    let moved = ipc::transfer(&mut src, h, &mut dst, r).unwrap();
    assert!(dst.get(names[0], r).is_err());
    assert!(src.get(h, r).is_err());
    assert_eq!(dst.get(moved, r).unwrap().kind, ObjectKind::Memory);
    assert!(dst.get(moved, Rights::WRITE).is_err());
    dst.retire_entries();
    assert_eq!(dst.count(), 0);
    assert!(dst.close(moved).is_err());
}

#[test]
fn registration_and_launch_refusals_roll_back_without_consuming_a_generation() {
    let _guard = OWNER.lock().unwrap();
    let initial = ipc::port_stats();
    let p = ipc::port_create();
    ipc::port_pin(p).unwrap();
    assert!(svcmgr::register(spec("bad", &[p, 0], 0)).is_err());
    assert!(svcmgr::register(spec("many", &[p; ipc::MAX_HANDLES + 1], 0)).is_err());
    assert_eq!(ipc::port_counts_full(p), Some((1, 0, 0)));
    let mut setup = spec("broken", &[p], 0);
    setup.program = "refuse".into();
    svcmgr::register(setup).unwrap();
    for _ in 0..2 {
        assert!(svcmgr::start("broken").is_err());
        assert_eq!(svcmgr::epoch_of("broken"), Some(0));
        assert_eq!(svcmgr::pid_of("broken"), None);
        assert_eq!(ipc::port_counts_full(p), Some((2, 0, 0)));
    }
    finish("broken");
    assert!(ipc::port_unpin(p));
    drained(initial);
}

#[test]
fn wire_epoch_cannot_wrap_in_one_registration() {
    let _guard = OWNER.lock().unwrap();
    let initial = ipc::port_stats();
    let name = "epochs";
    svcmgr::register(spec(name, &[], u32::MAX)).unwrap();
    for epoch in 1..=u16::MAX {
        svcmgr::start(name).unwrap();
        assert_eq!(svcmgr::epoch_of(name), Some(epoch));
        svcmgr::stop(name).unwrap();
    }
    assert!(svcmgr::start(name).is_err());
    assert_eq!(svcmgr::owner_of(name), None);
    assert_eq!(svcmgr::epoch_of(name), Some(u16::MAX));
    finish(name);
    drained(initial);
}

#[test]
fn effective_kernel_checks_identity_and_reserves_slot_through_release() {
    // Structural guard on integration points, separate from the host behavior tests.
    let source = include_str!("revision-f/source/kernel/src/proc.rs");
    let publish = source.split_once("fn spawn_profile(").unwrap().1
        .split_once("Ok((published_owner, granted))").unwrap().0;
    let ordered = |text: &str, values: &[&str]| {
        let mut tail = text;
        for v in values { tail = tail.split_once(v).unwrap().1; }
    };
    ordered(publish, &["p.generation += 1;", "published_owner = u64::from(pid)", "p.handles.retire_entries();",
        "p.generation != (published_owner >> 32)", "runq_push(&mut sg, tid)"]);
    let reap = source.split_once("fn reap_checked(").unwrap().1.split_once("runs.commit();").unwrap().0;
    ordered(reap, &["owner.is_some_and", "p.reaping", "reaping = true", "let _claim = ReapClaim",
        "handles.retire_entries()", "p.present = false", "release_handle_ref(region_id)"]);
    assert!(!reap.contains("p.reaping = false"));
    assert!(source.contains("!slot.present && !slot.reaping && slot.thread != PID_RESERVED"));
    assert!(!source.contains(".handles = crate::ipc::HandleTable::new();"));
}
