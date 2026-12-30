//! Use the actual saved-frame definition and the existing group lifecycle.
use groups::sched_model::cpu_budget::Limit;
use groups::syscall::SyscallFrame;
use groups::thread_group::entry::{Borrowed, Fault};
use groups::thread_group::*;
use groups::thread_v1::{self as sdk, Call, Packet};

#[derive(Default)]
struct Service(u32);
impl Endpoint for Service {
    fn revoke(&mut self) { self.0 += 1; assert_eq!(self.0, 1); }
}

type Threads = Group<Service>;
const TEXT: u64 = 0x20_000;
const CONTROL: u64 = 0x40_000;
const TLS: u64 = 0x70_000;
const ARG: u64 = 0xfc31_ab12_6543_2101;
const IN: u64 = 0x10_0000;

fn page(addr: u64) -> Page {
    let access = match addr {
        TEXT => Access::Execute,
        CONTROL => Access::Write,
        _ => Access::Read,
    };
    Page { base:addr, frame:addr+0x200_0000, access }
}

fn group() -> Threads {
    let mut g = Group::new(Service::default(),Limit::new(100,10,7,15).unwrap(),15,4,0).unwrap();
    for addr in [TEXT,CONTROL,TLS,IN,IN+4096] { g.map(page(addr)).unwrap(); }
    g
}

fn packet() -> Packet { Packet::new(TEXT+7, ARG, 4097, 0, CONTROL, TLS+128) }

fn frame(call: Call, stack: u64) -> SyscallFrame {
    let [rdi,rsi,rdx,r10,r8] = call.args;
    SyscallFrame { rax: call.number, rcx:TEXT, r11:0x202,
        rdi,rsi,rdx,r10,r8,r9:stack, rbx:13,rbp:14,r12:15,r13:16,r14:17,r15:18 }
}

fn spawn(g: &mut Threads, owner: Id, req: &Packet, offset: usize, stack: u64) -> Start {
    let mut memory = [0xd3u8;8192];
    memory[offset..offset+56].copy_from_slice(req.bytes());
    let before = memory;
    let pins = [
        Borrowed::new(g.owner(),page(IN),memory[..4096].try_into().unwrap()),
        Borrowed::new(g.owner(),page(IN+4096),memory[4096..].try_into().unwrap()),
    ];
    let saved = frame(req.at(IN+offset as u64), stack);
    let count = 1 + usize::from(offset+56>4096);
    let Effect::Allocate(res) = g.trap(owner, &saved, &pins[..count]).unwrap() else {panic!()};
    assert_eq!(before, memory);
    g.commit(res,Allocation::Mapped).unwrap()
}

fn status(g:&mut Threads, id:Id, code:i64) {
    assert_eq!(g.trap(id,&frame(sdk::exit(code),0x77_778),&[]),Ok(Effect::Terminate));
    assert_eq!(g.trap(id,&frame(sdk::current(),0x88_889),&[]),Err(Fault::Stale));
}

#[test]
fn every_aligned_offset_and_saved_stack() {
    let mut g=group();
    let p=g.owner();
    let mut crossings=0;
    let mut total=0;
    let mut last=None;
    for offset in (0..4096).step_by(8) {
        for stack in [0x70_040,0x40_000,0x7fff_abcd_0000] {
            let t=spawn(&mut g,p,&packet(),offset,stack);
            assert_eq!((t.entry,t.arg,t.pages,t.tls),(TEXT+7,ARG,2,TLS+128));
            assert_eq!((t.ordinary_mask,t.is_rt),(3,false));
            assert_eq!(g.trap(t.id,&frame(sdk::current(),stack),&[]), Ok(Effect::Return(t.id.raw())));
            if let Some(old)=last {
                assert_ne!(t.id,old);
                assert_eq!(g.trap(old,&frame(sdk::set_tls(TLS),stack),&[]),Err(Fault::Stale));
            }
            last=Some(t.id);
            assert_eq!(g.trap(t.id,&frame(sdk::set_tls(TLS+9),stack),&[]),Ok(Effect::Return(0)));
            assert_eq!(g.registers(t.id).unwrap().tls,TLS+9);
            assert_eq!(g.registers(p).unwrap().tls,0);
            assert_eq!(g.trap(t.id,&frame(sdk::set_tls(0),stack),&[]),Ok(Effect::Return(0)));
            assert_eq!(g.registers(t.id).unwrap().tls,0);
            let result=(stack ^ ARG) as i64;
            status(&mut g,t.id,result);
            assert_eq!(g.join(p,t.id),Ok(Join::Ready(result)));
            assert_eq!(g.occupied(),1);
            assert_eq!(g.remaining(0),10);
            crossings+=usize::from(offset>4040);
            total+=1;
        }
    }
    assert_eq!((total,crossings),(1536,18));
    println!("THREAD_ENTRY offsets=512 stacks=3 crossings=18 creates=1536 unique_consumptions=1536");
}

#[test]
fn literal_protocol_bytes_and_full_width_reserved_words() {
    assert_eq!(core::mem::size_of::<SyscallFrame>(), 120);
    assert_eq!(core::mem::offset_of!(SyscallFrame,r9),64);
    assert_eq!(core::mem::align_of::<Packet>(),8);
    let bytes = packet();
    assert_eq!(&bytes.bytes()[..8],&[1,0,56,0,0,0,0,0]);
    for (i,value) in [TEXT+7,ARG,4097,0,CONTROL,TLS+128].into_iter().enumerate() {
        assert_eq!(&bytes.bytes()[8+i*8..16+i*8],&value.to_le_bytes());
    }
    let mut g=group();
    let p=g.owner();
    let mut raw=[0u8;4096]; raw[..56].copy_from_slice(bytes.bytes());
    let b=[Borrowed::new(p,page(IN),&raw)];
    let mut checks=0;
    for (call,first) in [(bytes.at(IN),2),(sdk::current(),0),(sdk::exit(-2),1),(sdk::set_tls(TLS),1)] {
        for k in first..5 {
            for bit in 0..64 {
                let mut bad=call;
                bad.args[k]=1u64<<bit;
                let pins=if call.number==43 {&b[..]} else {&[][..]};
                assert_eq!(g.trap(p,&frame(bad,TLS+33),pins),Err(Fault::Invalid));
                checks+=1;
            }
        }
    }
    assert_eq!(checks,1024);
    for n in [0,42,47,48,49,43+(1u64<<32),u64::MAX] {
        let mut call=bytes.at(IN);
        call.number=n;
        assert_eq!(g.trap(p,&frame(call,TLS),&b),Err(Fault::Invalid));
    }
    assert_eq!(g.registers(p).unwrap().tls,0);
    assert_eq!(g.occupied(),1);
    println!("THREAD_WORDS bits=1024 foreign_ops=7 caller_intact=1");
}

#[test]
fn malformed_blocks_and_missing_second_page() {
    let mut g=group();
    let p=g.owner();
    let req=packet();
    for bit in 0..64 {
        let mut raw=[0u8;4096];
        raw[..56].copy_from_slice(req.bytes());
        raw[bit/8]^=1<<(bit%8);
        let pins=[Borrowed::new(p,page(IN),&raw)];
        assert_eq!(g.trap(p,&frame(req.at(IN),0),&pins),Err(Fault::Invalid));
    }
    let mut raw=[0u8;4096]; raw[..56].copy_from_slice(req.bytes());
    let view=Borrowed::new(p,page(IN),&raw);
    for len in [0,1,48,55,57,(1u64<<32)+56,u64::MAX] {
        let mut call=req.at(IN); call.args[1]=len;
        assert_eq!(g.trap(p,&frame(call,0),&[view]),Err(Fault::Invalid));
    }
    for ptr in [0,0xfff8,IN+1,IN+7,0x0000_7fff_ffff_ffc8,u64::MAX-7] {
        assert_eq!(g.trap(p,&frame(req.at(ptr),0),&[view]),Err(Fault::Invalid));
    }
    assert_eq!(g.trap(p,&frame(req.at(IN+4088),0),&[view]),Err(Fault::Denied));
    assert_eq!(g.trap(p,&frame(req.at(IN),0),&[]),Err(Fault::Denied));
    assert_eq!(g.trap(p,&frame(sdk::current(),0),&[view]),Err(Fault::Invalid));
    assert_eq!(g.trap(p,&frame(req.at(IN),0),&[view,view]),Err(Fault::Invalid));
    assert_eq!(g.occupied(),1);
}

#[test]
fn foreign_frames_and_stale_borrows() {
    let mut g=group();
    let p=g.owner();
    let other=group();
    let q=other.owner();
    let mut data=[0;4096]; data[..56].copy_from_slice(packet().bytes());
    let call=frame(packet().at(IN),0);
    let a=page(IN);
    let valid=Borrowed::new(p,a,&data);
    for pin in [
        Borrowed::new(q,a,&data),
        Borrowed::new(p,Page{frame:a.frame+4096,..a},&data),
        Borrowed::new(p,Page{access:Access::Write,..a},&data),
        Borrowed::new(p,page(IN+4096),&data),
    ] {
        assert_eq!(g.trap(p,&call,&[pin]),Err(Fault::Denied));
    }
    assert_eq!(g.trap(q,&call,&[valid]),Err(Fault::Stale));
    assert_eq!(g.trap(p,&frame(packet().at(TEXT),0),&[Borrowed::new(p,page(TEXT),&data)]),Err(Fault::Denied));
    assert_eq!(g.occupied(),1);
    g.kill();
    assert!(g.drained());
    assert_eq!(g.trap(p,&call,&[valid]),Err(Fault::Stale));
    assert_eq!(g.service().0,1);
}

#[test]
fn control_aliases_are_refused_before_publication() {
    let mut g=group();
    let p=g.owner();
    for dest in [CONTROL,CONTROL+32,CONTROL+64,u64::MAX-20] {
        let mut data=[0;4096];
        let req=Packet::new(TEXT,0,0,0,dest,0);
        data[16..72].copy_from_slice(req.bytes());
        let b=Borrowed::new(p,page(CONTROL),&data);
        assert_eq!(g.trap(p,&frame(req.at(CONTROL+16),0),&[b]),Err(Fault::Invalid));
        assert_eq!(g.occupied(),1);
    }
    let mut data=[0;4096];
    let req=Packet::new(TEXT,0,0,0,CONTROL+64,0);
    data[8..64].copy_from_slice(req.bytes());
    let b=Borrowed::new(p,page(CONTROL),&data);
    let Effect::Allocate(token)=g.trap(p,&frame(req.at(CONTROL+8),0),&[b]).unwrap() else {panic!()};
    let t=g.commit(token,Allocation::Mapped).unwrap();
    assert_eq!(t.pages,16);
    assert!(matches!(g.join(p,t.id),Ok(Join::Waiting(_))));
    assert_eq!(g.trap(p,&frame(sdk::current(),0),&[]),Err(Fault::Unavailable));
    status(&mut g,t.id,i64::MIN);
    assert_eq!(g.pending(),0);
    assert_eq!(g.record(p,t.id).unwrap()[8..16],i64::MIN.to_le_bytes());
    assert_eq!(g.join(p,t.id),Ok(Join::Ready(i64::MIN)));
    assert_eq!(g.counts().wakes,1);
}

#[test]
fn failure_cleanup_and_irreversible_exit() {
    let mut g=group();
    let p=g.owner();
    let mut data=[0;4096]; data[..56].copy_from_slice(packet().bytes());
    let b=Borrowed::new(p,page(IN),&data);
    let call=frame(packet().at(IN),0x81_000);
    for fail in [Allocation::NoPin,Allocation::NoFrame,Allocation::MapFailed] {
        let Effect::Allocate(token)=g.trap(p,&call,&[b]).unwrap() else {panic!()};
        assert_eq!(g.commit(token,fail),Err(Error::Resources));
        assert_eq!(g.commit(token,Allocation::Mapped),Err(Error::Gone));
        assert_eq!(g.occupied(),1);
    }
    let Effect::Allocate(token)=g.trap(p,&call,&[b]).unwrap() else {panic!()};
    status(&mut g,p,-7);
    assert!(!g.drained());
    assert_eq!(g.service().0,1);
    assert_eq!(g.commit(token,Allocation::Mapped),Err(Error::Sealed));
    assert!(g.drained());
    assert_eq!(g.service().0,1);
    assert_eq!(g.counts().publications,0);
    println!("THREAD_UNWIND allocation_failures=3 replay=3 teardown=1 starts_after_exit=0");
}

#[test]
fn bad_mappings_flags_and_stack_size_keep_budget() {
    let mut g=group();
    let p=g.owner();
    for (req,why) in [
        (Packet::new(CONTROL,0,1,0,CONTROL,0),Fault::Denied),
        (Packet::new(TEXT,0,1,0,IN+4096,0),Fault::Denied),
        (Packet::new(TEXT,0,1,0,CONTROL,0xa0_000),Fault::Denied),
        (Packet::new(TEXT,0,1,0,CONTROL,u64::MAX),Fault::Invalid),
        (Packet::new(TEXT,0,1,1,CONTROL,0),Fault::Invalid),
        (Packet::new(TEXT,0,1,1<<32,CONTROL,0),Fault::Invalid),
        (Packet::new(TEXT,0,255*4096+1,0,CONTROL,0),Fault::Invalid),
        (Packet::new(TEXT,0,u64::MAX,0,CONTROL,0),Fault::Invalid),
    ] {
        let mut data=[0;4096];
        data[..56].copy_from_slice(req.bytes());
        let b=Borrowed::new(p,page(IN),&data);
        assert_eq!(g.trap(p,&frame(req.at(IN),TLS),&[b]),Err(why));
        assert_eq!(g.occupied(),1);
        assert_eq!(g.remaining(0),10);
        assert_eq!(why.legacy(),u64::MAX);
    }
    for why in [Fault::Invalid,Fault::Denied,Fault::Stale,Fault::Unavailable,Fault::Exhausted] {
        assert_eq!(why.legacy(),u64::MAX);
    }
}

#[test]
fn detached_children_and_exhaustion() {
    let mut g=group();
    let p=g.owner();
    let req=Packet::new(TEXT,ARG,255*4096,1,0,0);
    let mut children=Vec::new();
    for _ in 0..7 {
        let live=spawn(&mut g,p,&req,4056,CONTROL);
        assert_eq!(live.pages,255);
        assert_ne!(live.id.raw(),0);
        assert_eq!(g.join(p,live.id),Err(Error::Detached));
        children.push(live.id);
    }
    let mut data=[0;4096];
    data[..56].copy_from_slice(req.bytes());
    let b=Borrowed::new(p,page(IN),&data);
    assert_eq!(g.trap(p,&frame(req.at(IN),0x1234),&[b]),Err(Fault::Exhausted));
    assert_eq!(g.occupied(),8);
    for id in children { status(&mut g,id,0); }
    assert_eq!(g.occupied(),1);
    assert_eq!(g.counts().publications,0);
}
