//! Host checks for Stage E2: OQ1-OQ4 in the group and the adapter, and the
//! group CPU policy of the new `thread_proc` module.
//!
//! OQ1: the group's mirror is cleared at the start and end of every call,
//! with a stack-local dedupe of the pages one call names; a reservation's
//! plan and control word can be read back while it prepares; a thread exit
//! that leaves other members live holds its slot with an operation until
//! the kernel has finished with the member. OQ2: the CPU policy comes from
//! the process (`thread_proc::group_cpu_policy`, built by the glue's
//! `make_group`). OQ3: the process endpoint is unchanged. OQ4: THREAD_SELF
//! and the control record name the same generation-tagged group id.
//!
//! [REAL] tests run the real group, adapter, policy and `make_group` with a
//! modelled walk and user copy. [GUARD] tests read the real kernel sources
//! with comment lines removed. No test here models kernel code.
use groups::sched_model::cpu_budget::Limit;
use groups::syscall::SyscallFrame;
use groups::thread_adapter::{fetch, Caller, Leaf, ProcessService, Route, Table, UserCopy, Walk};
use groups::thread_group::entry::Fault;
use groups::thread_group::{Allocation, Effect, Error, Id, Op};
use groups::thread_kernel::make_group;
use groups::thread_model::{slot_top, unpack_tid, CONTROL_OFF_TID, FLAG_DETACHED};
use groups::thread_proc::{group_cpu_policy, GroupCpuPolicy};
use groups::thread_v1::{self as sdk, Call, Packet};
use std::cell::RefCell;

const GLUE: &str = include_str!("../../kernel/src/thread_kernel.rs");
const ADAPTER: &str = include_str!("../../kernel/src/thread_adapter.rs");
const GROUP: &str = include_str!("../../kernel/src/thread_group.rs");
const RULES: &str = include_str!("../../kernel/src/thread_proc.rs");
const PROC: &str = include_str!("../../kernel/src/proc.rs");
const MAIN_RS: &str = include_str!("../../kernel/src/main.rs");

const TEXT: u64 = 0x20_000;
const CONTROL: u64 = 0x40_000;
const TLS: u64 = 0x70_000;
const IN: u64 = 0x10_0000;
const SPARE: u64 = 0x80_0000;
const ARG: u64 = 0x5eed_0000_0002;
const FRAMES: u64 = 0x200_0000;
const MAIN: Caller = Caller { pid: 5, pid_generation: 3, tid: 9, tid_generation: 7 };

type Tab = Table<ProcessService, 2>;
type Outcome = std::result::Result<Effect, Fault>;

// ---- Source helpers ---------------------------------------------------------

/// `source` without its comment lines (`//`, `///`, `//!`).
fn code_only(source: &str) -> String {
    source
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .map(|l| format!("{l}\n"))
        .collect()
}

/// Offset of `needle`, which must occur exactly once in `text`.
fn once(text: &str, needle: &str) -> usize {
    assert_eq!(text.matches(needle).count(), 1, "`{needle}` must appear exactly once");
    text.find(needle).unwrap_or(0)
}

/// The text from `start` up to, not including, the next `end`.
fn between<'a>(source: &'a str, start: &str, end: &str) -> &'a str {
    let at = once(source, start);
    let rest = &source[at..];
    let stop = rest
        .find(end)
        .unwrap_or_else(|| panic!("missing `{end}` after `{start}`"));
    &rest[..stop]
}

fn in_order(text: &str, needles: &[&str]) {
    let at: Vec<usize> = needles.iter().map(|n| once(text, n)).collect();
    assert!(at.windows(2).all(|w| w[0] < w[1]), "out of order: {needles:?}");
}

// ---- Modelled user memory and walk -------------------------------------------

struct User {
    bytes: Vec<u8>,
    copies: u32,
}

impl UserCopy for User {
    fn copy(&mut self, address: u64, out: &mut [u8]) -> bool {
        self.copies += 1;
        let Some(start) = address.checked_sub(IN) else { return false };
        let Ok(start) = usize::try_from(start) else { return false };
        let Some(src) = self.bytes.get(start..).and_then(|s| s.get(..out.len())) else { return false };
        out.copy_from_slice(src);
        true
    }
}

/// User memory holding `req` at `IN`.
fn user(req: &Packet) -> User {
    let mut bytes = vec![0xd3u8; 8192];
    bytes[..56].copy_from_slice(req.bytes());
    User { bytes, copies: 0 }
}

/// User memory for calls that copy nothing.
fn nobody() -> User {
    User { bytes: Vec::new(), copies: 0 }
}

/// The caller's pinned tables: one leaf per page, and every page walked.
struct Space {
    pages: Vec<(u64, Leaf)>,
    walks: RefCell<Vec<u64>>,
}

impl Walk for Space {
    fn leaf(&self, page: u64) -> Option<Leaf> {
        self.walks.borrow_mut().push(page);
        self.pages.iter().find(|(base, _)| *base == page).map(|(_, l)| *l)
    }
}

impl Space {
    fn edit(&mut self, base: u64) -> &mut Leaf {
        &mut self.pages.iter_mut().find(|(b, _)| *b == base).unwrap().1
    }
    fn walked(&self, page: u64) -> usize {
        self.walks.borrow().iter().filter(|p| **p == page).count()
    }
}

fn leaf(frame: u64, writable: bool, executable: bool) -> Leaf {
    Leaf { frame, user: true, writable, executable }
}

fn space() -> Space {
    Space {
        pages: vec![
            (TEXT, leaf(TEXT + FRAMES, false, true)),
            (CONTROL, leaf(CONTROL + FRAMES, true, false)),
            (TLS, leaf(TLS + FRAMES, true, false)),
            (IN, leaf(IN + FRAMES, false, false)),
            (IN + 4096, leaf(IN + 4096 + FRAMES, false, false)),
        ],
        walks: RefCell::new(Vec::new()),
    }
}

fn packet(flags: u64, control: u64) -> Packet {
    Packet::new(TEXT + 7, ARG, 4097, flags, control, TLS + 128)
}

fn frame(call: Call) -> SyscallFrame {
    let [rdi, rsi, rdx, r10, r8] = call.args;
    SyscallFrame { rax: call.number, rcx: TEXT, r11: 0x202,
        rdi, rsi, rdx, r10, r8, r9: 0x7000, rbx: 13, rbp: 14, r12: 15, r13: 16, r14: 17, r15: 18 }
}

/// Phase 1 then phase 2, in the order the kernel glue runs them.
fn call(t: &mut Tab, who: Caller, f: &SyscallFrame, mem: &mut User, s: &Space) -> Outcome {
    let mut scratch = [[0u8; 4096]; 2];
    let fetched = fetch(f, mem, &mut scratch);
    t.trap(who, f, fetched, &scratch, s)
}

fn opened() -> (Tab, Id) {
    let mut t: Tab = Table::new();
    let p = group_cpu_policy(15, 4, 15, Some(7), 0);
    let owner = t.open(MAIN, || make_group(p)).unwrap();
    (t, owner)
}

/// A committed child bound to `kid`.
fn spawn(t: &mut Tab, s: &Space, flags: u64, control: u64, kid: Caller) -> Id {
    let req = packet(flags, control);
    let mut mem = user(&req);
    let Ok(Effect::Allocate(res)) = call(t, MAIN, &frame(req.at(IN)), &mut mem, s) else {
        panic!("spawn refused")
    };
    let start = t.commit(MAIN.pid, res, Allocation::Mapped).unwrap();
    t.bind(kid, start.id).unwrap();
    start.id
}

/// A thread exit as the glue runs it under G1: the operation taken before
/// `trap`, given back at once when the exit sealed the group, then `settle`.
fn exit(t: &mut Tab, who: Caller, code: i64, s: &Space) -> (Option<Op>, Route) {
    let f = frame(sdk::exit(code));
    let mut op = t.retain_exit(who, &f);
    let result = call(t, who, &f, &mut nobody(), s);
    assert_eq!(result, Ok(Effect::Terminate));
    if result.is_err() || t.is_sealed(who.pid) {
        if let Some(op) = op.take() {
            assert!(t.release_exit_op(who.pid, op));
        }
    }
    (op, t.settle(who.pid, &f, result))
}

fn kid(tid: u16, generation: u32) -> Caller {
    Caller { tid, tid_generation: generation, ..MAIN }
}

fn occupied(t: &Tab) -> usize {
    t.group(MAIN.pid, MAIN.pid_generation).unwrap().occupied()
}

// ---- Tests ------------------------------------------------------------------

/// [REAL] A-MUST-2: descriptor, control word and TLS on one page are
/// mirrored once in one call; two pages of one call on the same frame are
/// still refused by the group.
#[test]
fn test_e2_colocated_packet_control_tls_on_one_page_accepted() {
    let (mut t, _) = opened();
    let mut s = space();
    s.edit(IN).writable = true;
    let req = Packet::new(TEXT + 7, ARG, 4097, 0, IN + 64, IN + 128);
    let mut mem = user(&req);
    let Ok(Effect::Allocate(res)) = call(&mut t, MAIN, &frame(req.at(IN)), &mut mem, &s) else { panic!() };
    let names = [IN, IN + 64, IN + 128];
    let colocated = names.iter().filter(|va| **va & !0xfff == IN).count();
    assert_eq!((s.walked(IN), s.walked(TEXT)), (3, 1), "each name walked, the page mapped once");
    assert_eq!(t.reserved(MAIN.pid, res).unwrap().1, Some(IN + FRAMES + 64));
    let start = t.commit(MAIN.pid, res, Allocation::Mapped).unwrap();
    assert_eq!((start.entry, start.arg, start.tls, start.pages), (TEXT + 7, ARG, IN + 128, 2));
    assert_eq!(mem.copies, 1);

    // Same-call aliases: the descriptor page on the entry page's frame, the
    // control page on the TLS page's frame.
    let mut aliases = Vec::new();
    let mut a = space();
    a.edit(IN).frame = TEXT + FRAMES;
    aliases.push(a);
    let mut b = space();
    b.edit(CONTROL).frame = TLS + FRAMES;
    aliases.push(b);
    let (mut t, _) = opened();
    let req = packet(0, CONTROL);
    let mut mem = user(&req);
    let mut alias_denied = 0;
    for s in &aliases {
        assert_eq!(call(&mut t, MAIN, &frame(req.at(IN)), &mut mem, s), Err(Fault::Denied));
        assert_eq!(occupied(&t), 1);
        alias_denied += 1;
    }
    // Nothing of the refused calls is left: the next clean spawn is accepted.
    let Ok(Effect::Allocate(res)) = call(&mut t, MAIN, &frame(req.at(IN)), &mut mem, &space()) else { panic!() };
    assert_eq!(t.commit(MAIN.pid, res, Allocation::NoFrame), Err(Fault::Exhausted));
    println!("STAGEE2_COLOCATED colocated={colocated} alias_denied={alias_denied}");
}

/// [REAL] OQ1: with the mirror cleared per call, a page remapped since the
/// last call is accepted, and 32 different pages in a row never fill it.
#[test]
fn test_e2_clear_mirror_accepts_remapped_frame_and_survives_32_pages() {
    let (mut t, owner) = opened();
    let req = packet(0, CONTROL);
    let mut mem = user(&req);
    let f = frame(req.at(IN));
    let Ok(Effect::Allocate(res)) = call(&mut t, MAIN, &f, &mut mem, &space()) else { panic!() };
    assert_eq!(t.commit(MAIN.pid, res, Allocation::NoFrame), Err(Fault::Exhausted));
    let mut remaps = 0;
    for base in [IN, TEXT, CONTROL, TLS] {
        let mut moved = space();
        moved.edit(base).frame += 0x10_0000;
        let Ok(Effect::Allocate(res)) = call(&mut t, MAIN, &f, &mut mem, &moved) else { panic!("{base:#x}") };
        let control = if base == CONTROL { CONTROL + FRAMES + 0x10_0000 } else { CONTROL + FRAMES };
        assert_eq!(t.reserved(MAIN.pid, res).unwrap().1, Some(control), "the control word as walked now");
        assert_eq!(t.commit(MAIN.pid, res, Allocation::NoFrame), Err(Fault::Exhausted));
        remaps += 1;
    }
    let mut s = space();
    for k in 0..32 {
        let base = SPARE + k * 4096;
        s.pages.push((base, leaf(base + FRAMES, true, false)));
    }
    let mut pages = 0;
    for k in 0..32 {
        let base = SPARE + k * 4096 + 8;
        assert_eq!(call(&mut t, MAIN, &frame(sdk::set_tls(base)), &mut nobody(), &s), Ok(Effect::Return(0)));
        let g = t.group(MAIN.pid, MAIN.pid_generation).unwrap();
        assert_eq!(g.registers(owner).unwrap().tls, base);
        pages += 1;
    }
    let Ok(Effect::Allocate(res)) = call(&mut t, MAIN, &f, &mut mem, &s) else { panic!() };
    assert_eq!(t.commit(MAIN.pid, res, Allocation::NoFrame), Err(Fault::Exhausted));
    // An invalid page in the current walk is still refused.
    let mut bad = space();
    bad.edit(IN).executable = true;
    assert_eq!(call(&mut t, MAIN, &f, &mut mem, &bad), Err(Fault::Denied));
    assert_eq!(occupied(&t), 1);
    println!("STAGEE2_REMAP remaps={remaps} pages={pages}");
}

/// [REAL] OQ1 + A-MUST-4: `reserved` gives the plan and the control word's
/// physical address only while the reservation prepares.
#[test]
fn test_e2_reserved_returns_plan_and_control_phys_rejects_live_or_stale() {
    let (mut t, _) = opened();
    let s = space();
    let joinable = packet(0, CONTROL);
    let mut mem = user(&joinable);
    let f = frame(joinable.at(IN));
    let (mut plans, mut rolled_back_refused, mut live_refused) = (0, 0, 0);

    // Rolled back: the plan is readable, then gone.
    let Ok(Effect::Allocate(res)) = call(&mut t, MAIN, &f, &mut mem, &s) else { panic!() };
    let (plan, control) = t.reserved(MAIN.pid, res).unwrap();
    assert_eq!((plan.entry, plan.arg, plan.tls, plan.pages, control), (TEXT + 7, ARG, TLS + 128, 2, Some(CONTROL + FRAMES)));
    plans += 1;
    assert_eq!(t.commit(MAIN.pid, res, Allocation::NoFrame), Err(Fault::Exhausted));
    assert_eq!(t.reserved(MAIN.pid, res), Err(Fault::Stale));
    rolled_back_refused += 1;

    // Committed: the plan is what commit returns; afterwards it is live.
    let Ok(Effect::Allocate(res)) = call(&mut t, MAIN, &f, &mut mem, &s) else { panic!() };
    let (plan, control) = t.reserved(MAIN.pid, res).unwrap();
    assert_eq!(control, Some(CONTROL + FRAMES));
    plans += 1;
    let start = t.commit(MAIN.pid, res, Allocation::Mapped).unwrap();
    assert_eq!(start, plan);
    assert_eq!(start.sp, slot_top(unpack_tid(start.id.raw())));
    assert_eq!(t.reserved(MAIN.pid, res), Err(Fault::Stale));
    live_refused += 1;

    // Detached: no control word. Another pid, or another group's
    // reservation, is never read.
    let detached = packet(FLAG_DETACHED, 0);
    let mut dmem = user(&detached);
    let Ok(Effect::Allocate(res)) = call(&mut t, MAIN, &frame(detached.at(IN)), &mut dmem, &s) else { panic!() };
    assert_eq!(t.reserved(MAIN.pid, res).unwrap().1, None);
    let mut foreign_refused = 0;
    assert_eq!(t.reserved(MAIN.pid + 1, res), Err(Fault::Stale));
    foreign_refused += 1;
    let (mut other, _) = opened();
    let mut omem = user(&detached);
    let Ok(Effect::Allocate(theirs)) = call(&mut other, MAIN, &frame(detached.at(IN)), &mut omem, &s) else { panic!() };
    assert_eq!(t.reserved(MAIN.pid, theirs), Err(Fault::Stale));
    foreign_refused += 1;
    assert_eq!(t.commit(MAIN.pid, res, Allocation::NoFrame), Err(Fault::Exhausted));
    assert_eq!(other.commit(MAIN.pid, theirs, Allocation::NoFrame), Err(Fault::Exhausted));
    println!("STAGEE2_RESERVED joinable={plans} detached=1 rolled_back_refused={rolled_back_refused} live_refused={live_refused} foreign_refused={foreign_refused}");
}

/// [REAL] A-MUST-3: the last live member's exit seals the group even with an
/// exited joinable sibling still holding its slot; the group drains.
#[test]
fn test_e2_sealed_exit_with_exited_joinable_sibling_drains_group() {
    let (mut t, owner) = opened();
    let s = space();
    let child = spawn(&mut t, &s, 0, CONTROL, kid(10, 1));
    assert!(t.has_other_live(MAIN.pid, owner) && t.has_other_live(MAIN.pid, child));
    let (op, route) = exit(&mut t, kid(10, 1), 7, &s);
    assert_eq!(route, Route::ThreadExit(7));
    let op = op.expect("a live owner: the exit holds its slot");
    let mut retained = 0;
    retained += usize::from(occupied(&t) == 2);
    // Off its CPU, the member's operation is released; the joinable slot
    // stays for its published status.
    assert!(t.release_exit_op(MAIN.pid, op));
    let g = t.group(MAIN.pid, MAIN.pid_generation).unwrap();
    assert_eq!((g.occupied(), g.status(owner, child)), (2, Ok(Some(7))));
    assert!(!t.has_other_live(MAIN.pid, owner));
    // The owner is the last live member: no operation, the group seals.
    let (op, route) = exit(&mut t, MAIN, -2, &s);
    assert_eq!((op, route), (None, Route::ProcessExit(-2)));
    let g = t.group(MAIN.pid, MAIN.pid_generation).unwrap();
    assert!(g.sealed() && g.drained());
    assert_eq!(g.service().revoked(), 1);
    let sealed_drain = usize::from(g.drained());
    println!("STAGEE2_SEALED exited_sibling=1 retained={retained} sealed_drain={sealed_drain}");
}

/// [REAL] A-MUST-3 + A-MUST-7 + A-SHOULD-2: an exit that leaves the group
/// live keeps the member's slot until `finish_exited_member`; that releases
/// the operation, drops the control word and unbinds the kernel thread. A
/// detached or sealed member has no control word left (Gone), as expected.
#[test]
fn test_e2_unsealed_exit_retains_slot_until_finish_exited_member_incl_detached_and_sealed() {
    let (mut t, _) = opened();
    let s = space();
    let mut retained = 0;

    // Joinable.
    let j = spawn(&mut t, &s, 0, CONTROL, kid(10, 1));
    let (op, route) = exit(&mut t, kid(10, 1), 1, &s);
    assert_eq!(route, Route::ThreadExit(1));
    assert_eq!(occupied(&t), 2);
    retained += 1;
    assert!(t.finish_exited_member(MAIN.pid, op, j));
    assert_eq!(occupied(&t), 1);
    assert_eq!(t.caller(kid(10, 1)), Err(Fault::Stale));
    let joinable_ack = 1;

    // Two detached members.
    let d1 = spawn(&mut t, &s, FLAG_DETACHED, 0, kid(11, 1));
    let d2 = spawn(&mut t, &s, FLAG_DETACHED, 0, kid(12, 1));
    let mut detached_ack = 0;
    for (who, id) in [(kid(11, 1), d1), (kid(12, 1), d2)] {
        let before = occupied(&t);
        let (op, route) = exit(&mut t, who, 2, &s);
        assert_eq!(route, Route::ThreadExit(2));
        assert!(op.is_some());
        assert_eq!(occupied(&t), before, "the detached member's slot is held");
        retained += 1;
        assert!(t.finish_exited_member(MAIN.pid, op, id), "Gone is expected");
        assert_eq!(occupied(&t), before - 1);
        assert_eq!(t.caller(who), Err(Fault::Stale));
        detached_ack += 1;
    }

    // Sealed while a member is still finishing.
    let last = spawn(&mut t, &s, 0, CONTROL, kid(13, 1));
    let (op, route) = exit(&mut t, kid(13, 1), 3, &s);
    assert_eq!(route, Route::ThreadExit(3));
    retained += 1;
    let (none, route) = exit(&mut t, MAIN, 4, &s);
    assert_eq!((none, route), (None, Route::ProcessExit(4)));
    let g = t.group(MAIN.pid, MAIN.pid_generation).unwrap();
    assert!(g.sealed() && !g.drained(), "the finishing member still holds its slot");
    let mut sealed_ack = 0;
    assert!(t.finish_exited_member(MAIN.pid, op, last), "Gone is expected once sealed");
    sealed_ack += 1;
    assert!(t.group(MAIN.pid, MAIN.pid_generation).unwrap().drained());
    // A process the table does not hold is refused.
    assert!(!t.finish_exited_member(MAIN.pid + 1, None, last));
    println!("STAGEE2_EXIT_RETAIN retained={retained} joinable_ack={joinable_ack} detached_ack={detached_ack} sealed_ack={sealed_ack}");
}

/// [REAL] A-MUST-7 + OQ4: 16 joinable spawn/exit/finish cycles reuse the
/// same slot and control word; THREAD_SELF and the control record give the
/// same group id; reusing the control word before finish is Busy.
#[test]
fn test_e2_joinable_churn_16_cycles_reuses_slots_and_control_va() {
    let (mut t, owner) = opened();
    let s = space();
    let req = packet(0, CONTROL);
    let mut ids: Vec<u64> = Vec::new();
    let (mut cycles, mut early_reuse_busy, mut slot_reused, mut self_ids) = (0, 0, 0, 0);
    for cycle in 0..16u32 {
        let who = kid(10, cycle + 1);
        let id = spawn(&mut t, &s, 0, CONTROL, who);
        slot_reused += u32::from(unpack_tid(id.raw()) == 2);
        assert_eq!(call(&mut t, who, &frame(sdk::current()), &mut nobody(), &s), Ok(Effect::Return(id.raw())));
        let record = t.group(MAIN.pid, MAIN.pid_generation).unwrap().record(owner, id).unwrap();
        let tid = u64::from_le_bytes(record[CONTROL_OFF_TID..CONTROL_OFF_TID + 8].try_into().unwrap());
        self_ids += u32::from(tid == id.raw());
        let (op, route) = exit(&mut t, who, i64::from(cycle), &s);
        assert_eq!(route, Route::ThreadExit(i64::from(cycle)));
        if cycle == 0 {
            let mut mem = user(&req);
            assert_eq!(call(&mut t, MAIN, &frame(req.at(IN)), &mut mem, &s), Err(Fault::Unavailable));
            early_reuse_busy += 1;
        }
        assert!(t.finish_exited_member(MAIN.pid, op, id));
        assert_eq!(occupied(&t), 1);
        ids.push(id.raw());
        cycles += 1;
    }
    let mut unique = ids.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), ids.len(), "every cycle has a new generation");
    assert!(!t.is_sealed(MAIN.pid));
    println!("STAGEE2_CHURN joinable_cycles={cycles} early_reuse_busy={early_reuse_busy} slot_reused={slot_reused} self_ids={self_ids}");
}

/// [REAL] B-MUST-2 / OQ2: the real `thread_proc::group_cpu_policy` and the
/// real `make_group`. An RT parent pinned to an isolated CPU is demoted; a
/// budget mask narrows the group; a zero or disjoint mask is refused before
/// `Limit::new` could widen it.
#[test]
fn test_e2_cpu_policy_accepts_rt_parent_and_refuses_zero_budget_mask() {
    let eligible = 0b1011;
    let isolated = 0b0100;
    let policy = group_cpu_policy(0b0100, isolated, eligible, None, 9).expect("RT parent");
    assert_eq!(policy, GroupCpuPolicy { affinity: 0b1011, rt_isolated: isolated, limit_mask: eligible, eligible, now: 9 });
    let g = make_group(Some(policy)).unwrap();
    let start = g.registers(g.owner()).unwrap();
    assert_eq!((start.ordinary_mask, start.is_rt), (0b1011, false));
    let rt_parent_ok = 1;

    let mut budgeted_ok = 0;
    for (parent, budget, mask) in [(0b0011, 0b0010, 0b0010), (0b1011, 0b1_0001, 0b0001)] {
        let p = group_cpu_policy(parent, isolated, eligible, Some(budget), 0).unwrap();
        assert_eq!(p.limit_mask, budget & eligible);
        let g = make_group(Some(p)).unwrap();
        assert_eq!(g.registers(g.owner()).unwrap().ordinary_mask, mask);
        budgeted_ok += 1;
    }

    let mut zero_mask_refused = 0;
    // A zero mask would be widened to every eligible CPU by `Limit::new`.
    assert_eq!(Limit::new(1, 1, 0, eligible).unwrap().mask(), eligible);
    assert_eq!(group_cpu_policy(0b0011, isolated, eligible, Some(0), 0), None);
    zero_mask_refused += 1;
    assert_eq!(group_cpu_policy(0b0001, isolated, eligible, Some(0b1000), 0), None);
    zero_mask_refused += 1;
    assert_eq!(make_group(None).err(), Some(Error::NoCpu));
    println!("STAGEE2_OQ2 rt_parent_ok={rt_parent_ok} budgeted_ok={budgeted_ok} zero_mask_refused={zero_mask_refused}");
}

/// [GUARD] OQ1 in the adapter source: no `shadow`, the mirror cleared at
/// the start and end of `Table::trap`, the per-call dedupe before
/// `Group::map`, and the adapter's purity pin (`crate::` == 4).
#[test]
fn test_e2_adapter_shadow_removed_guard() {
    let code = code_only(ADAPTER);
    assert_eq!(code.matches("shadow").count(), 0);
    assert_eq!(ADAPTER.matches("shadow").count(), 0);
    let trap = between(&code, "    pub fn trap(&mut self, who: Caller", "\n    }\n");
    assert_eq!(trap.matches("e.group.clear_mirror();").count(), 2);
    let first = trap.find("e.group.clear_mirror();").unwrap();
    let last = trap.rfind("e.group.clear_mirror();").unwrap();
    let work = once(trap, "let result = e.checked(id, frame, fetched, scratch, walk);");
    assert!(first < work && work < last, "clear, mirror and trap, clear");
    assert_eq!(trap.matches('?').count(), 2, "no early return between the two clears");
    assert!(trap[last..].contains("result"), "the result is returned after the clear");
    let mirror = between(&code, "    fn mirror(", "\n    }\n");
    in_order(mirror, &[
        "if let Some(old) = seen.iter().flatten().find(|p| p.base == base) {",
        "match self.group.map(page) {",
    ]);
    once(&code, "const NAMED: usize = 5;");
    once(&code, "type Seen = [Option<Page>; NAMED];");
    assert_eq!(ADAPTER.matches("crate::").count(), 4, "workflow adapter purity");
    assert!(!ADAPTER.contains("unsafe") && !ADAPTER.contains("alloc::"));
    let group = code_only(GROUP);
    for line in [
        "pub fn clear_mirror(&mut self) { self.memory.fill(None); }",
        "pub fn reserved(&self, r: Reservation) -> Result<(Start, Option<u64>)> {",
        "pub fn has_other_live(&self, caller: Id) -> bool {",
        "pub fn ack_published(&mut self, id: Id) -> Result<()> {",
    ] {
        once(&group, line);
    }
    println!("STAGEE2_ADAPTER shadow=0 clear_mirror=2 crate_paths=4 seen_slots=5 group_methods=4");
}

/// [GUARD] B-MUST-9: in `run`, the exit operation is taken before `trap` and
/// given back under G1 when the exit was refused or sealed. Stage E5b (the
/// E2-era refusal is replaced): an exit that leaves other members live gives
/// its operation and member to its kernel thread under G1, after `trap`;
/// `Route::ThreadExit` comes after `Done::Exit(code)`, takes no guard, drops
/// the pin, then wakes the joiners and reports `Done::ThreadExit`, with no
/// `todo!` or `unreachable!`. Stage E5b-r3: the group opens in the
/// never-inlined `open_group`.
#[test]
fn test_e2_live_thread_exit_stashed_then_left_guard() {
    let code = code_only(GLUE);
    let run = between(&code, "pub fn run<K: Kernel>", "\npub fn call<");
    in_order(run, &[
        "let mut g1 = k.lock();",
        "let policy = K::cpu_policy(&mut g1, who);",
        "let table = K::threads(&mut g1);",
        "open_group(table, who, policy)",
        "exit_op = table.retain_exit(who, frame);",
        "table.trap(who, frame, fetched, &scratch, &walk)",
        "if result.is_err() || table.is_sealed(who.pid) {",
        "if let Ok(Route::ThreadExit(code)) = step {",
        "Ok(id) => K::stash_thread_exit(&mut g1, who.tid, exit_op.take(), id),",
        "drop(g1);",
        "Done::Exit(code)",
        "Route::ThreadExit(code) => {",
        "Done::ThreadExit(code)\n        }\n        Route::Refuse => {",
    ]);
    assert_eq!(run.matches(".release_exit_op(who.pid, op);").count(), 2);
    // Stage E5b-r3: the group is opened out of line, the only call of the
    // wrapper; `run` keeps no group in its frame.
    once(&code, "#[inline(never)]\nfn open_group(table: &mut Threads, who: Caller, policy: Option<GroupCpuPolicy>) -> Result<Id, Fault> {\n    table.open(who, || make_group(policy))\n}\n");
    assert_eq!(code.matches("open_group(").count(), 2);
    assert!(!run.contains("table.open("));
    let g1 = once(run, "if result.is_err() || table.is_sealed(who.pid) {");
    let g1_end = once(run, "drop(g1);");
    for at in run.match_indices(".release_exit_op(who.pid, op);").map(|(i, _)| i) {
        assert!(g1 < at && at < g1_end, "every exit operation is released under G1");
    }
    let stash = once(run, "K::stash_thread_exit(&mut g1, who.tid, exit_op.take(), id)");
    assert!(stash < g1_end);
    let arm = between(run, "Route::ThreadExit(code) => {", "Route::Refuse => {");
    in_order(arm, &["drop(pin);", "k.wake_control_key(phys);", "Done::ThreadExit(code)"]);
    assert!(!arm.contains("k.lock()") && !arm.contains("k.exit(") && !arm.contains("return"));
    for banned in ["todo!", "unreachable!", "unimplemented!"] {
        assert_eq!(code.matches(banned).count(), 0, "`{banned}` in the glue");
    }
    once(&code, "Done::ThreadExit(code) => k.leave_thread(code),");
    // The pure route: an unsealed exit is a thread exit, never a refusal.
    let adapter = code_only(ADAPTER);
    once(&adapter, "Ok(Effect::Terminate) => Route::ThreadExit(code),");
    once(&adapter, "fn exit_registers(frame: &SyscallFrame) -> bool {");
    println!("STAGEE2_THREAD_EXIT after_process_exit=1 stash_g1=1 op_released_g1=2 guard_in_arm=0 wake_after_pin=1 todo=0 unreachable=0");
}

/// [GUARD] OQ2: `proc::group_cpu_policy_locked` gathers inputs and delegates
/// to `thread_proc::group_cpu_policy`; `Live::cpu_policy` forwards to it; the
/// only `Limit::new` of the glue is in `make_group`; the placeholder group
/// (`fn group()`) is gone.
#[test]
fn test_e2_proc_group_cpu_policy_guard() {
    let proc_code = code_only(PROC);
    let body = between(&proc_code, "pub(crate) fn group_cpu_policy_locked(", "\n}\n");
    in_order(body, &[
        "let parent_affinity = t.affinity;",
        "let rt_isolated = rt_isolated_cpus();",
        "let eligible = ordinary_cpus(rt_isolated);",
        "let budget_mask = table(sg)[pid as usize].cpu_budget.as_ref().map(|b| b.mask());",
        "crate::thread_proc::group_cpu_policy(parent_affinity, rt_isolated, eligible, budget_mask, budget_clock())",
    ]);
    assert!(!body.contains("Limit::new") && !body.contains("&mut sg") && !body.contains("lock_sched"));
    // Stage E5b: the spawn's G2 reads the live policy through it too.
    assert_eq!(proc_code.matches("group_cpu_policy_locked(").count(), 2);
    assert_eq!(proc_code.matches("thread_proc::").count(), 2, "the return type and the call");
    let glue = code_only(GLUE);
    once(&glue, "        fn cpu_policy(guard: &mut SchedGuard, who: Caller) -> Option<GroupCpuPolicy> {\n            proc::group_cpu_policy_locked(guard, who.pid, who.tid)\n        }\n");
    once(&glue, "    fn cpu_policy(guard: &mut Self::Guard, who: Caller) -> Option<GroupCpuPolicy>;\n");
    assert_eq!(glue.matches("cpu_policy(").count(), 3, "trait, run, Live");
    let make = between(&glue, "pub fn make_group(", "\n}\n");
    once(make, "let limit = Limit::new(1, 1, u64::from(p.limit_mask), p.eligible).ok_or(Error::NoCpu)?;");
    assert_eq!(glue.matches("Limit::new(").count(), 1);
    assert_eq!(glue.matches("fn group(").count() + glue.matches("K::group").count(), 0);
    let rules = code_only(RULES);
    once(&rules, "if limit_mask == 0 || affinity & !rt_isolated & limit_mask == 0 {");
    once(&rules, "let affinity = policy::child_affinity(parent_affinity, rt_isolated) & eligible;");
    println!("STAGEE2_POLICY delegates=1 live_hook=1 limit_sites=1 placeholder=0");
}

/// [GUARD] `main.rs` declares `thread_proc` once next to the glue, still
/// declares `thread_kernel` once and never names `thread_entry`;
/// `thread_proc.rs` carries no crate-level attribute.
#[test]
fn test_e2_main_rs_thread_proc_module_guard() {
    let main = code_only(MAIN_RS);
    once(&main, "#[allow(dead_code)]\nmod thread_proc;\n");
    once(&main, "mod thread_proc;");
    once(&main, "#[allow(dead_code)]\nmod thread_kernel;\n");
    once(&main, "mod thread_kernel;");
    assert_eq!(MAIN_RS.matches("thread_entry").count(), 0);
    assert_eq!(MAIN_RS.matches("thread_words").count(), 0);
    assert!(!RULES.contains("#!["), "no crate-level attribute in thread_proc.rs");
    assert_eq!(RULES.matches("crate::").count(), 1, "only thread_model");
    assert!(!RULES.contains("unsafe"));
    println!("STAGEE2_MAIN thread_proc=1 thread_kernel=1 thread_entry=0 crate_attrs=0");
}
