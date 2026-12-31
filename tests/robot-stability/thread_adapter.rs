//! Host checks for the pure syscall 43-46 adapter (Stage B). User memory and
//! the pinned page walk are modeled; the group lifecycle is the real one.
use groups::sched_model::cpu_budget::Limit;
use groups::syscall::SyscallFrame;
use groups::thread_adapter::*;
use groups::thread_group::entry::Fault;
use groups::thread_group::*;
use groups::thread_v1::{self as sdk, Call, Packet};
use std::cell::Cell;
use std::rc::Rc;

const TEXT: u64 = 0x20_000;
const CONTROL: u64 = 0x40_000;
const TLS: u64 = 0x70_000;
const IN: u64 = 0x10_0000;
const ARG: u64 = 0xfc31_ab12_6543_2101;
const SPARE: u64 = 0x80_0000;
const MAIN: Caller = Caller { pid: 5, pid_generation: 3, tid: 9, tid_generation: 7 };
const OTHER: Caller = Caller { pid: 6, pid_generation: 1, tid: 20, tid_generation: 1 };

type Made<E> = std::result::Result<Group<E>, Error>;
type Outcome = std::result::Result<Effect, Fault>;

fn limit() -> Limit { Limit::new(100,10,7,15).unwrap() }
fn new_group() -> Made<ProcessService> { Group::new(ProcessService::new(),limit(),15,4,0) }
fn never() -> Made<ProcessService> { panic!("no group may be created here") }

struct Counted(Rc<Cell<u32>>);
impl Endpoint for Counted {
    fn revoke(&mut self) { self.0.set(self.0.get()+1); }
}
fn counted(revoked: &Rc<Cell<u32>>) -> impl FnOnce() -> Made<Counted> {
    let revoked = revoked.clone();
    move || Group::new(Counted(revoked),limit(),15,4,0)
}

struct User { base: u64, bytes: Vec<u8>, copies: u32 }
impl UserCopy for User {
    fn copy(&mut self, address: u64, out: &mut [u8]) -> bool {
        self.copies += 1;
        let Some(start) = address.checked_sub(self.base) else { return false };
        let Ok(start) = usize::try_from(start) else { return false };
        let Some(src) = self.bytes.get(start..).and_then(|s| s.get(..out.len())) else { return false };
        out.copy_from_slice(src);
        true
    }
}
fn user(offset: usize, req: &Packet) -> User {
    let mut bytes = vec![0xd3u8; 8192];
    bytes[offset..offset+56].copy_from_slice(req.bytes());
    User { base: IN, bytes, copies: 0 }
}

struct Space(Vec<(u64, Leaf)>);
impl Walk for Space {
    fn leaf(&self, page: u64) -> Option<Leaf> {
        self.0.iter().find(|(base,_)| *base == page).map(|(_,leaf)| *leaf)
    }
}
fn leaf(frame: u64, writable: bool, executable: bool) -> Leaf {
    Leaf { frame, user: true, writable, executable }
}
fn space() -> Space {
    Space(vec![
        (TEXT, leaf(TEXT+0x200_0000,false,true)),
        (CONTROL, leaf(CONTROL+0x200_0000,true,false)),
        (TLS, leaf(TLS+0x200_0000,true,false)),
        (IN, leaf(IN+0x200_0000,false,false)),
        (IN+4096, leaf(IN+4096+0x200_0000,false,false)),
    ])
}
fn edit(s: &mut Space, base: u64) -> &mut Leaf {
    &mut s.0.iter_mut().find(|(b,_)| *b == base).unwrap().1
}

fn packet() -> Packet { Packet::new(TEXT+7, ARG, 4097, 0, CONTROL, TLS+128) }

fn frame(call: Call, stack: u64) -> SyscallFrame {
    let [rdi,rsi,rdx,r10,r8] = call.args;
    SyscallFrame { rax: call.number, rcx:TEXT, r11:0x202,
        rdi,rsi,rdx,r10,r8,r9:stack, rbx:13,rbp:14,r12:15,r13:16,r14:17,r15:18 }
}

/// Phase 1 then phase 2, in the order the kernel glue runs them.
fn call<E: Endpoint, const N: usize>(t: &mut Table<E, N>, who: Caller, f: &SyscallFrame,
                                     mem: &mut User, s: &Space) -> Outcome {
    let mut scratch = [[0u8; 4096]; 2];
    let fetched = fetch(f, mem, &mut scratch);
    t.trap(who, f, fetched, &scratch, s)
}

fn opened<const N: usize>() -> (Table<ProcessService, N>, Id) {
    let mut t: Table<ProcessService, N> = Table::new();
    let owner = t.open(MAIN, new_group).unwrap();
    (t, owner)
}

#[test]
fn test_table_maps_pid_generation_to_group() {
    let mut t: Table<ProcessService, 4> = Table::new();
    assert!(t.group(MAIN.pid, MAIN.pid_generation).is_none());
    let owner = t.open(MAIN, new_group).unwrap();
    let g = t.group(MAIN.pid, MAIN.pid_generation).unwrap();
    assert_eq!(g.owner(), owner);
    assert!(!g.sealed());
    assert_eq!(g.service().revoked(), 0);
    assert!(t.group(MAIN.pid, MAIN.pid_generation+1).is_none());
    assert!(t.group(MAIN.pid+1, MAIN.pid_generation).is_none());
    // The same process opens the same group again; nothing new is created.
    assert_eq!(t.open(MAIN, never), Ok(owner));
    // A group the policy refuses leaves no slot behind.
    let refused = Caller { pid: 7, ..OTHER };
    assert_eq!(t.open(refused, || Group::new(ProcessService::new(),limit(),0,0,0)), Err(Fault::Unavailable));
    assert!(t.group(refused.pid, refused.pid_generation).is_none());
    let second = t.open(OTHER, new_group).unwrap();
    assert_ne!(second, owner);
    assert_eq!(t.group(OTHER.pid, OTHER.pid_generation).unwrap().owner(), second);
    assert_eq!(t.group(MAIN.pid, MAIN.pid_generation).unwrap().owner(), owner);
}

#[test]
fn test_table_maps_kernel_thread_to_group_id() {
    let (mut t, owner) = opened::<4>();
    let s = space();
    let mut mem = user(0, &packet());
    assert_eq!(t.caller(MAIN), Ok(owner));
    let kid = Caller { tid: 10, tid_generation: 1, ..MAIN };
    assert_eq!(t.caller(kid), Err(Fault::Stale));
    assert_eq!(t.caller(Caller { tid_generation: MAIN.tid_generation+1, ..MAIN }), Err(Fault::Stale));
    let Effect::Allocate(res) = call(&mut t, MAIN, &frame(packet().at(IN), 0x7000), &mut mem, &s).unwrap() else { panic!() };
    let child = t.commit(MAIN.pid, res, Allocation::Mapped).unwrap();
    assert_eq!(t.bind(kid, child.id), Ok(()));
    assert_eq!(t.caller(kid), Ok(child.id));
    assert_eq!(t.caller(MAIN), Ok(owner));
    // One kernel thread per member, one member per kernel thread.
    assert_eq!(t.bind(kid, child.id), Err(Fault::Invalid));
    assert_eq!(t.bind(Caller { tid: 11, ..kid }, owner), Err(Fault::Invalid));
    assert_eq!(t.bind(Caller { pid_generation: 9, ..kid }, child.id), Err(Fault::Stale));
    assert_eq!(call(&mut t, kid, &frame(sdk::current(), 0), &mut mem, &s), Ok(Effect::Return(child.id.raw())));
    assert_eq!(call(&mut t, MAIN, &frame(sdk::current(), 0), &mut mem, &s), Ok(Effect::Return(owner.raw())));
    assert_eq!(mem.copies, 1);
}

#[test]
fn test_table_unknown_pid_is_stale() {
    let mut t: Table<ProcessService, 4> = Table::new();
    let s = space();
    let mut mem = user(0, &packet());
    assert_eq!(t.caller(MAIN), Err(Fault::Stale));
    assert_eq!(call(&mut t, MAIN, &frame(sdk::current(), 0), &mut mem, &s), Err(Fault::Stale));
    assert_eq!(call(&mut t, MAIN, &frame(packet().at(IN), 0), &mut mem, &s), Err(Fault::Stale));
    assert!(t.group(MAIN.pid, MAIN.pid_generation).is_none());
    assert!(t.release(MAIN.pid, MAIN.pid_generation));
    assert_eq!(t.commit(MAIN.pid, first_reservation(), Allocation::NoFrame), Err(Fault::Stale));
    let owner = t.open(MAIN, new_group).unwrap();
    assert_eq!(call(&mut t, MAIN, &frame(sdk::current(), 0), &mut mem, &s), Ok(Effect::Return(owner.raw())));
    assert_eq!(t.caller(OTHER), Err(Fault::Stale));
}

/// A reservation from a group outside the table under test.
fn first_reservation() -> Reservation {
    let (mut t, _) = opened::<1>();
    let mut mem = user(0, &packet());
    let Ok(Effect::Allocate(res)) = call(&mut t, MAIN, &frame(packet().at(IN), 0), &mut mem, &space()) else { panic!() };
    res
}

#[test]
fn test_adapter_stale_process_generation_is_stale() {
    let revoked = Rc::new(Cell::new(0));
    let mut t: Table<Counted, 4> = Table::new();
    let s = space();
    let mut mem = user(0, &packet());
    let old = t.open(MAIN, counted(&revoked)).unwrap();
    let next = Caller { pid_generation: MAIN.pid_generation+1, tid: 12, tid_generation: 1, ..MAIN };
    assert_eq!(t.caller(next), Err(Fault::Stale));
    assert_eq!(call(&mut t, next, &frame(sdk::current(), 0), &mut mem, &s), Err(Fault::Stale));
    assert_eq!(revoked.get(), 0);
    let new = t.open(next, counted(&revoked)).unwrap();
    assert_ne!(new, old);
    assert_eq!(revoked.get(), 1);
    assert!(t.group(MAIN.pid, MAIN.pid_generation).is_none());
    assert_eq!(t.caller(MAIN), Err(Fault::Stale));
    assert_eq!(t.caller(next), Ok(new));
    assert_eq!(call(&mut t, MAIN, &frame(sdk::current(), 0), &mut mem, &s), Err(Fault::Stale));
    assert_eq!(call(&mut t, next, &frame(sdk::current(), 0), &mut mem, &s), Ok(Effect::Return(new.raw())));
    assert_eq!(revoked.get(), 1);
}

#[test]
fn test_table_stale_generation_waits_for_drain() {
    let (mut t, _) = opened::<1>();
    let s = space();
    let mut mem = user(0, &packet());
    let Effect::Allocate(res) = call(&mut t, MAIN, &frame(packet().at(IN), 0), &mut mem, &s).unwrap() else { panic!() };
    let next = Caller { pid_generation: MAIN.pid_generation+1, ..MAIN };
    assert_eq!(t.open(next, never), Err(Fault::Unavailable));
    assert_eq!(t.caller(next), Err(Fault::Stale));
    let g = t.group(MAIN.pid, MAIN.pid_generation).unwrap();
    assert!(g.sealed() && !g.drained());
    assert_eq!(g.service().revoked(), 1);
    assert_eq!(t.open(next, never), Err(Fault::Unavailable));
    // The reservation still names its own group and rolls back there.
    assert_eq!(t.commit(next.pid, res, Allocation::NoFrame), Err(Fault::Stale));
    assert!(t.group(MAIN.pid, MAIN.pid_generation).unwrap().drained());
    let fresh = t.open(next, new_group).unwrap();
    assert_eq!(t.caller(next), Ok(fresh));
    assert_eq!(t.group(next.pid, next.pid_generation).unwrap().service().revoked(), 0);
}

#[test]
fn test_table_full_is_exhausted() {
    let mut t: Table<ProcessService, 2> = Table::new();
    let a = t.open(MAIN, new_group).unwrap();
    let b = t.open(OTHER, new_group).unwrap();
    let third = Caller { pid: 7, ..OTHER };
    assert_eq!(t.open(third, never), Err(Fault::Exhausted));
    assert_eq!(t.caller(third), Err(Fault::Stale));
    assert!(t.group(third.pid, third.pid_generation).is_none());
    assert_eq!(t.caller(MAIN), Ok(a));
    assert_eq!(t.caller(OTHER), Ok(b));
    assert_eq!(t.open(MAIN, never), Ok(a));
    assert_eq!(t.open(OTHER, never), Ok(b));
}

#[test]
fn test_table_reuse_after_release() {
    let (mut t, first) = opened::<1>();
    let s = space();
    let mut mem = user(0, &packet());
    assert_eq!(t.open(OTHER, never), Err(Fault::Exhausted));
    // A pending reservation keeps the released slot until it rolls back.
    let Effect::Allocate(res) = call(&mut t, MAIN, &frame(packet().at(IN), 0), &mut mem, &s).unwrap() else { panic!() };
    assert!(!t.release(MAIN.pid, MAIN.pid_generation));
    assert_eq!(t.group(MAIN.pid, MAIN.pid_generation).unwrap().service().revoked(), 1);
    assert_eq!(call(&mut t, MAIN, &frame(sdk::current(), 0), &mut mem, &s), Err(Fault::Stale));
    assert_eq!(t.open(OTHER, never), Err(Fault::Exhausted));
    assert_eq!(t.commit(MAIN.pid, res, Allocation::NoFrame), Err(Fault::Stale));
    assert!(t.release(MAIN.pid, MAIN.pid_generation));
    assert!(t.group(MAIN.pid, MAIN.pid_generation).is_none());
    assert!(t.release(MAIN.pid, MAIN.pid_generation));
    let second = t.open(OTHER, new_group).unwrap();
    assert_ne!(second, first);
    assert_eq!(t.caller(OTHER), Ok(second));
    assert_eq!(t.caller(MAIN), Err(Fault::Stale));
    assert_eq!(t.group(OTHER.pid, OTHER.pid_generation).unwrap().service().revoked(), 0);
}

#[test]
fn test_adapter_caller_from_scheduler_not_registers() {
    let mut t: Table<ProcessService, 4> = Table::new();
    let a = t.open(MAIN, new_group).unwrap();
    let b = t.open(OTHER, new_group).unwrap();
    let s = space();
    let mut mem = user(0, &packet());
    // Every free register names the other process's member.
    let mut f = frame(sdk::current(), b.raw());
    f.rcx = b.raw(); f.r11 = b.raw(); f.rbx = b.raw(); f.rbp = b.raw();
    f.r12 = b.raw(); f.r13 = b.raw(); f.r14 = b.raw(); f.r15 = b.raw();
    assert_eq!(call(&mut t, MAIN, &f, &mut mem, &s), Ok(Effect::Return(a.raw())));
    assert_eq!(call(&mut t, OTHER, &f, &mut mem, &s), Ok(Effect::Return(b.raw())));
    // A thread the scheduler does not know is Stale whatever the registers say.
    assert_eq!(call(&mut t, Caller { pid: 7, ..OTHER }, &f, &mut mem, &s), Err(Fault::Stale));
    assert_eq!(call(&mut t, Caller { tid: 21, ..OTHER }, &f, &mut mem, &s), Err(Fault::Stale));
    assert_eq!(mem.copies, 0);
}

#[test]
fn test_adapter_views_one_and_two_pages() {
    for (offset, pages) in [(0usize, 1usize), (8, 1), (4040, 1), (4048, 2), (4088, 2)] {
        let f = frame(packet().at(IN+offset as u64), 0);
        let (mut t, _) = opened::<1>();
        let mut mem = user(offset, &packet());
        let Effect::Allocate(res) = call(&mut t, MAIN, &f, &mut mem, &space()).unwrap() else { panic!() };
        let start = t.commit(MAIN.pid, res, Allocation::Mapped).unwrap();
        assert_eq!((start.entry, start.arg, start.pages, start.tls), (TEXT+7, ARG, 2, TLS+128));
        assert_eq!(mem.copies, 1);
        // Without the second page only a crossing descriptor is refused.
        let (mut t, _) = opened::<1>();
        let mut mem = user(offset, &packet());
        let mut half = space();
        half.0.retain(|(base,_)| *base != IN+4096);
        let want = if pages == 2 { Err(Fault::Denied) } else { Ok(()) };
        assert_eq!(call(&mut t, MAIN, &f, &mut mem, &half).map(|_| ()), want);
        assert_eq!(t.group(MAIN.pid, MAIN.pid_generation).unwrap().occupied(), 1 + usize::from(pages == 1));
    }
}

#[test]
fn test_adapter_single_user_fetch() {
    let (mut t, _) = opened::<1>();
    let s = space();
    let mut mem = user(4048, &packet());
    let f = frame(packet().at(IN+4048), 0);
    let mut scratch = [[0u8; 4096]; 2];
    assert_eq!(fetch(&f, &mut mem, &mut scratch), Fetch::Copied(IN+4048));
    assert_eq!(mem.copies, 1);
    // The user rewrites the descriptor after the copy. Nothing reads it again.
    mem.bytes.fill(0xff);
    let Effect::Allocate(res) = t.trap(MAIN, &f, Fetch::Copied(IN+4048), &scratch, &s).unwrap() else { panic!() };
    assert_eq!(mem.copies, 1);
    let start = t.commit(MAIN.pid, res, Allocation::Mapped).unwrap();
    assert_eq!((start.entry, start.arg, start.tls), (TEXT+7, ARG, TLS+128));
    // A refused copy is a refusal: no pages reach trap, which denies.
    let mut empty = User { base: IN, bytes: Vec::new(), copies: 0 };
    let mut scratch = [[0u8; 4096]; 2];
    assert_eq!(fetch(&f, &mut empty, &mut scratch), Fetch::Refused);
    assert_eq!(empty.copies, 1);
    assert_eq!(t.trap(MAIN, &f, Fetch::Refused, &scratch, &s), Err(Fault::Denied));
    // A copy from another address never stands in for this frame's.
    assert_eq!(t.trap(MAIN, &f, Fetch::Copied(IN), &scratch, &s), Err(Fault::Denied));
    assert_eq!(t.group(MAIN.pid, MAIN.pid_generation).unwrap().occupied(), 2);
}

#[test]
fn test_adapter_no_memory_touch_before_register_gate() {
    let (mut t, _) = opened::<1>();
    let s = space();
    let req = packet();
    let good = req.at(IN);
    let mut refused = Vec::new();
    for k in 1..5 {
        for bit in [0, 31, 63] {
            let mut c = good;
            c.args[k] ^= 1u64 << bit;
            refused.push(c);
        }
    }
    for ptr in [0, 0xfff8, IN+1, IN+4, 0x0000_7fff_ffff_ffc8, u64::MAX-7] {
        refused.push(req.at(ptr));
    }
    for n in [0, 42, 47, 43+(1u64<<32), u64::MAX] {
        let mut c = good;
        c.number = n;
        refused.push(c);
    }
    // r9 holds the valid descriptor address throughout; it is never used.
    let mut mem = user(0, &req);
    for c in &refused {
        let f = frame(*c, IN);
        assert_eq!(gate(&f), None);
        assert_eq!(call(&mut t, MAIN, &f, &mut mem, &s), Err(Fault::Invalid));
    }
    assert_eq!(mem.copies, 0);
    for c in [sdk::exit(3), sdk::current(), sdk::set_tls(TLS)] {
        let mut scratch = [[0u8; 4096]; 2];
        assert_eq!(fetch(&frame(c, IN), &mut mem, &mut scratch), Fetch::Refused);
    }
    assert_eq!(mem.copies, 0);
    assert_eq!(t.group(MAIN.pid, MAIN.pid_generation).unwrap().occupied(), 1);
    // A frame trap accepts passes the gate and is fetched exactly once.
    let mut accepted = 0;
    for offset in [0usize, 4048, 4088] {
        let mut mem = user(offset, &req);
        let f = frame(req.at(IN+offset as u64), 0);
        assert_eq!(gate(&f), Some(IN+offset as u64));
        let Effect::Allocate(res) = call(&mut t, MAIN, &f, &mut mem, &s).unwrap() else { panic!() };
        assert_eq!(t.commit(MAIN.pid, res, Allocation::NoFrame), Err(Fault::Exhausted));
        assert_eq!(mem.copies, 1);
        accepted += 1;
    }
    println!("ADAPTER_GATE refused={} copies=0 accepted={}", refused.len(), accepted);
}

#[test]
fn test_adapter_foreign_or_executable_page_denied() {
    let f = frame(packet().at(IN), 0);
    let mut cases = Vec::new();
    let mut s = space(); s.0.retain(|(base,_)| *base != IN); cases.push(s);
    let mut s = space(); edit(&mut s, IN).user = false; cases.push(s);
    let mut s = space(); edit(&mut s, IN).executable = true; cases.push(s);
    // One frame behind two pages is mirrored at most once.
    let mut s = space(); edit(&mut s, IN).frame = TEXT+0x200_0000; cases.push(s);
    for s in &cases {
        let (mut t, _) = opened::<1>();
        let mut mem = user(0, &packet());
        assert_eq!(call(&mut t, MAIN, &f, &mut mem, s), Err(Fault::Denied));
        assert_eq!(mem.copies, 1);
        assert_eq!(t.group(MAIN.pid, MAIN.pid_generation).unwrap().occupied(), 1);
    }
    // A descriptor inside the executable text page is never borrowed.
    let (mut t, _) = opened::<1>();
    let mut mem = User { base: TEXT, ..user(0, &packet()) };
    assert_eq!(call(&mut t, MAIN, &frame(packet().at(TEXT), 0), &mut mem, &space()), Err(Fault::Denied));
    // Another process's mirror is not this caller's.
    let mut t: Table<ProcessService, 2> = Table::new();
    t.open(MAIN, new_group).unwrap();
    t.open(OTHER, new_group).unwrap();
    let mut mem = user(0, &packet());
    assert!(call(&mut t, OTHER, &f, &mut mem, &space()).is_ok());
    let mut bare = space();
    bare.0.retain(|(base,_)| *base != IN);
    assert_eq!(call(&mut t, MAIN, &f, &mut mem, &bare), Err(Fault::Denied));
}

// Stage E2 re-pin (name kept for the 21-test census): the mirror is per
// call, so a valid remap since the last call is accepted; an invalid page
// in the current walk is still denied.
#[test]
fn test_adapter_remapped_page_denied() {
    let (mut t, _) = opened::<1>();
    let mut mem = user(0, &packet());
    let f = frame(packet().at(IN), 0);
    let Effect::Allocate(res) = call(&mut t, MAIN, &f, &mut mem, &space()).unwrap() else { panic!() };
    assert_eq!(t.commit(MAIN.pid, res, Allocation::NoFrame), Err(Fault::Exhausted));
    let mut writable = space();
    edit(&mut writable, IN).writable = true;
    let mut valid = vec![writable];
    for base in [IN, TEXT, CONTROL, TLS] {
        let mut moved = space();
        edit(&mut moved, base).frame += 0x10_0000;
        valid.push(moved);
    }
    for s in &valid {
        let Effect::Allocate(res) = call(&mut t, MAIN, &f, &mut mem, s).unwrap() else { panic!() };
        assert_eq!(t.commit(MAIN.pid, res, Allocation::NoFrame), Err(Fault::Exhausted));
    }
    let mut invalid = Vec::new();
    let mut s = space(); edit(&mut s, IN).executable = true; invalid.push(s);
    let mut s = space(); edit(&mut s, IN).user = false; invalid.push(s);
    let mut s = space(); edit(&mut s, IN).frame = TEXT+0x200_0000; invalid.push(s);
    let mut s = space(); edit(&mut s, TEXT).executable = false; invalid.push(s);
    for s in &invalid {
        assert_eq!(call(&mut t, MAIN, &f, &mut mem, s), Err(Fault::Denied));
    }
    assert_eq!(t.group(MAIN.pid, MAIN.pid_generation).unwrap().occupied(), 1);
    let Effect::Allocate(res) = call(&mut t, MAIN, &f, &mut mem, &space()).unwrap() else { panic!() };
    assert_eq!(t.commit(MAIN.pid, res, Allocation::NoFrame), Err(Fault::Exhausted));
}

// Stage E2 re-pin (name kept for the 21-test census): the mirror is cleared
// at the start and end of every call, so it never fills across calls; 17 and
// more sequential set-TLS pages all succeed, and so does the spawn after.
#[test]
fn test_adapter_mirror_full_is_exhausted() {
    let (mut t, owner) = opened::<1>();
    let mut s = space();
    for k in 0..17 {
        let base = SPARE + k*4096;
        s.0.push((base, leaf(base+0x200_0000, true, false)));
    }
    let mut mem = user(0, &packet());
    for k in 0..17 {
        let f = frame(sdk::set_tls(SPARE + k*4096 + 8), 0);
        assert_eq!(call(&mut t, MAIN, &f, &mut mem, &s), Ok(Effect::Return(0)));
    }
    let last = SPARE + 16*4096 + 8;
    assert_eq!(t.group(MAIN.pid, MAIN.pid_generation).unwrap().registers(owner).unwrap().tls, last);
    assert_eq!(call(&mut t, MAIN, &frame(sdk::set_tls(SPARE), 0), &mut mem, &s), Ok(Effect::Return(0)));
    let Effect::Allocate(res) = call(&mut t, MAIN, &frame(packet().at(IN), 0), &mut mem, &s).unwrap() else { panic!() };
    assert_eq!(t.commit(MAIN.pid, res, Allocation::NoFrame), Err(Fault::Exhausted));
    assert_eq!(t.group(MAIN.pid, MAIN.pid_generation).unwrap().occupied(), 1);
    assert_eq!(mem.copies, 1);
}

#[test]
fn test_adapter_r9_never_read() {
    let s = space();
    let mut seen = Vec::new();
    for stack in [0, IN+8, TLS+128, TEXT, CONTROL, 0xffff_8000_0000_0000, u64::MAX] {
        let (mut t, owner) = opened::<1>();
        let mut mem = user(8, &packet());
        let f = frame(packet().at(IN+8), stack);
        assert_eq!(gate(&f), Some(IN+8));
        let Effect::Allocate(res) = call(&mut t, MAIN, &f, &mut mem, &s).unwrap() else { panic!() };
        let start = t.commit(MAIN.pid, res, Allocation::Mapped).unwrap();
        seen.push((start.entry, start.arg, start.pages, start.tls, start.sp, start.ordinary_mask));
        // A refused pointer stays refused while r9 holds a valid one.
        let bad = frame(packet().at(IN+1), IN+8);
        assert_eq!(gate(&bad), None);
        assert_eq!(call(&mut t, MAIN, &bad, &mut mem, &s), Err(Fault::Invalid));
        assert_eq!(call(&mut t, MAIN, &frame(sdk::current(), stack), &mut mem, &s), Ok(Effect::Return(owner.raw())));
        assert_eq!(call(&mut t, MAIN, &frame(sdk::set_tls(0), stack), &mut mem, &s), Ok(Effect::Return(0)));
        assert_eq!(mem.copies, 1);
    }
    assert_eq!(seen.len(), 7);
    assert!(seen.windows(2).all(|w| w[0] == w[1]));
}

#[test]
fn test_adapter_set_tls_mirrors_named_page() {
    let (mut t, owner) = opened::<1>();
    let mut s = space();
    s.0.push((SPARE, leaf(SPARE+0x200_0000, true, false)));
    let mut mem = user(0, &packet());
    assert_eq!(call(&mut t, MAIN, &frame(sdk::set_tls(TLS+16), 0), &mut mem, &s), Ok(Effect::Return(0)));
    assert_eq!(t.group(MAIN.pid, MAIN.pid_generation).unwrap().registers(owner).unwrap().tls, TLS+16);
    // A page outside the walk is never mirrored: Foreign, reported as Denied.
    assert_eq!(call(&mut t, MAIN, &frame(sdk::set_tls(0x90_0000), 0), &mut mem, &s), Err(Fault::Denied));
    // A kernel-half base is refused by range; it is never walked.
    assert_eq!(call(&mut t, MAIN, &frame(sdk::set_tls(0xffff_8000_0000_0000), 0), &mut mem, &s), Err(Fault::Invalid));
    let mut bad = frame(sdk::set_tls(SPARE), 0);
    bad.rdx = 1;
    assert_eq!(call(&mut t, MAIN, &bad, &mut mem, &s), Err(Fault::Invalid));
    assert_eq!(t.group(MAIN.pid, MAIN.pid_generation).unwrap().registers(owner).unwrap().tls, TLS+16);
    assert_eq!(call(&mut t, MAIN, &frame(sdk::set_tls(SPARE), 0), &mut mem, &s), Ok(Effect::Return(0)));
    assert_eq!(t.group(MAIN.pid, MAIN.pid_generation).unwrap().registers(owner).unwrap().tls, SPARE);
    assert_eq!(call(&mut t, MAIN, &frame(sdk::set_tls(0), 0), &mut mem, &s), Ok(Effect::Return(0)));
    assert_eq!(t.group(MAIN.pid, MAIN.pid_generation).unwrap().registers(owner).unwrap().tls, 0);
    assert_eq!(mem.copies, 0);
}

#[test]
fn test_route_terminate_sealed_is_process_exit() {
    assert_eq!(route(Ok(Effect::Terminate), true, -3), Route::ProcessExit(-3));
    assert_eq!(route(Ok(Effect::Return(7)), true, 0), Route::Return(7));
    for fault in [Fault::Invalid, Fault::Stale, Fault::Denied, Fault::Exhausted, Fault::Unavailable] {
        assert_eq!(route(Err(fault), true, 0), Route::Return(u64::MAX));
    }
    let (mut t, _) = opened::<1>();
    let s = space();
    let mut mem = user(0, &packet());
    let f = frame(sdk::exit(-9), 0x1234);
    let result = call(&mut t, MAIN, &f, &mut mem, &s);
    assert_eq!(result, Ok(Effect::Terminate));
    let g = t.group(MAIN.pid, MAIN.pid_generation).unwrap();
    assert!(g.sealed() && g.drained());
    assert_eq!(g.service().revoked(), 1);
    assert_eq!(t.settle(MAIN.pid, &f, result), Route::ProcessExit(-9));
    assert_eq!(t.group(MAIN.pid, MAIN.pid_generation).unwrap().service().revoked(), 1);
    assert_eq!(call(&mut t, MAIN, &frame(sdk::current(), 0), &mut mem, &s), Err(Fault::Stale));
    assert!(t.release(MAIN.pid, MAIN.pid_generation));
}

// Stage E2 re-pin (name kept for the 21-test census): an unsealed exit is
// routed as `Route::ThreadExit`; the slot is held by the exit operation
// taken before `trap`; the glue's interim refusal releases the operation and
// seals the group, as `settle` did before.
#[test]
fn test_route_terminate_unsealed_refused_after_kill() {
    assert_eq!(route(Ok(Effect::Terminate), false, 4), Route::ThreadExit(4));
    let (mut t, _) = opened::<1>();
    let s = space();
    let mut mem = user(0, &packet());
    let Effect::Allocate(res) = call(&mut t, MAIN, &frame(packet().at(IN), 0), &mut mem, &s).unwrap() else { panic!() };
    let child = t.commit(MAIN.pid, res, Allocation::Mapped).unwrap();
    let kid = Caller { tid: 10, tid_generation: 1, ..MAIN };
    t.bind(kid, child.id).unwrap();
    let f = frame(sdk::exit(4), 0);
    let op = t.retain_exit(MAIN, &f).expect("a live sibling keeps the exit slot");
    let result = call(&mut t, MAIN, &f, &mut mem, &s);
    assert_eq!(result, Ok(Effect::Terminate));
    let g = t.group(MAIN.pid, MAIN.pid_generation).unwrap();
    assert!(!g.sealed());
    assert_eq!(g.occupied(), 2);
    assert_eq!(g.service().revoked(), 0);
    assert_eq!(t.settle(MAIN.pid, &f, result), Route::ThreadExit(4));
    assert!(!t.is_sealed(MAIN.pid));
    assert!(t.release_exit_op(MAIN.pid, op));
    assert!(t.kill_process(MAIN.pid, MAIN.pid_generation));
    let g = t.group(MAIN.pid, MAIN.pid_generation).unwrap();
    assert!(g.sealed() && g.drained());
    assert_eq!(g.service().revoked(), 1);
    assert_eq!(call(&mut t, kid, &frame(sdk::current(), 0), &mut mem, &s), Err(Fault::Stale));
}

#[test]
fn test_route_allocate_noframe_rolls_back_budget_intact() {
    let (mut t, _) = opened::<1>();
    let s = space();
    let mut mem = user(0, &packet());
    let f = frame(packet().at(IN), 0x81_000);
    for round in 1..=3 {
        let result = call(&mut t, MAIN, &f, &mut mem, &s);
        let Ok(Effect::Allocate(res)) = result else { panic!() };
        assert_eq!(route(result, false, 0), Route::Commit(res));
        assert_eq!(t.settle(MAIN.pid, &f, result), Route::Commit(res));
        assert_eq!(t.commit(MAIN.pid, res, Allocation::NoFrame), Err(Fault::Exhausted));
        assert_eq!(t.commit(MAIN.pid, res, Allocation::Mapped), Err(Fault::Stale));
        let g = t.group(MAIN.pid, MAIN.pid_generation).unwrap();
        assert_eq!((g.occupied(), g.remaining(0), g.sealed()), (1, 10, false));
        assert_eq!(g.counts().publications, 0);
        assert_eq!(mem.copies, round);
    }
    assert_eq!(Fault::Exhausted.legacy(), u64::MAX);
}

#[test]
fn test_adapter_spawn_refuses_page_gone_after_mirror() {
    let (mut t, _) = opened::<1>();
    let mut mem = user(0, &packet());
    let f = frame(packet().at(IN), 0);
    // Prime: one valid spawn mirrors the descriptor, entry, control and TLS pages.
    let Effect::Allocate(res) = call(&mut t, MAIN, &f, &mut mem, &space()).unwrap() else { panic!() };
    assert_eq!(t.commit(MAIN.pid, res, Allocation::NoFrame), Err(Fault::Exhausted));
    let mut refused = 0;
    for base in [IN, TEXT, CONTROL, TLS] {
        let mut gone = space();
        gone.0.retain(|(b,_)| *b != base);
        let mut kernel = space();
        edit(&mut kernel, base).user = false;
        for s in [&gone, &kernel] {
            assert_eq!(call(&mut t, MAIN, &f, &mut mem, s), Err(Fault::Denied));
            let g = t.group(MAIN.pid, MAIN.pid_generation).unwrap();
            assert_eq!((g.occupied(), g.remaining(0), g.sealed()), (1, 10, false));
            refused += 1;
        }
    }
    // The same group still spawns once the walk shows every page again.
    let Effect::Allocate(res) = call(&mut t, MAIN, &f, &mut mem, &space()).unwrap() else { panic!() };
    assert_eq!(t.commit(MAIN.pid, res, Allocation::NoFrame), Err(Fault::Exhausted));
    assert_eq!(mem.copies, 10);
    println!("ADAPTER_STALE spawn_refused={} pages=4 copies={}", refused, mem.copies);
}

#[test]
fn test_adapter_set_tls_refuses_page_gone_after_mirror() {
    let (mut t, owner) = opened::<1>();
    let mut mem = user(0, &packet());
    assert_eq!(call(&mut t, MAIN, &frame(sdk::set_tls(TLS+16), 0), &mut mem, &space()), Ok(Effect::Return(0)));
    let mut gone = space();
    gone.0.retain(|(b,_)| *b != TLS);
    let mut kernel = space();
    edit(&mut kernel, TLS).user = false;
    let mut refused = 0;
    for s in [&gone, &kernel] {
        for base in [TLS+16, TLS+32] {
            assert_eq!(call(&mut t, MAIN, &frame(sdk::set_tls(base), 0), &mut mem, s), Err(Fault::Denied));
            assert_eq!(t.group(MAIN.pid, MAIN.pid_generation).unwrap().registers(owner).unwrap().tls, TLS+16);
            refused += 1;
        }
    }
    assert_eq!(call(&mut t, MAIN, &frame(sdk::set_tls(TLS+32), 0), &mut mem, &space()), Ok(Effect::Return(0)));
    assert_eq!(t.group(MAIN.pid, MAIN.pid_generation).unwrap().registers(owner).unwrap().tls, TLS+32);
    assert_eq!(mem.copies, 0);
    println!("ADAPTER_STALE_TLS refused={} copies=0", refused);
}
