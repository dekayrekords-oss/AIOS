use std::{cell::RefCell,rc::Rc};
use aios_service_proto::ids::AccountId;
use aios_ps2kbd::{Decoder,InputConsumer,InputEvent,InputQueue,SequencedInput};
use aios_vfs::selected::Right;
use desktop_apps::{wm::HEAP_PIXELS,notes_client::Home};
use work_path::{Output,Mode,Format,Drain,Feed};
use work_runtime::State;
use work_fence::{Delivery,Failed,Owner,Phase,Record,Report,Seat};
use vault::Vault;

const HZ:u64=1_000_000;
const USER:AccountId=AccountId(7);
const PAD:u32=0x9105_ed00;
struct Page {
    mode:Mode,pixels:Vec<u32>,calls:usize,short:usize,shift:usize,
    queries:usize,swap:usize,offline:bool,
}
#[derive(Clone)]
struct Display(Rc<RefCell<Page>>);
impl Output for Display {
    fn mode(&self)->Option<Mode>{
        let mut p=self.0.borrow_mut();
        p.queries+=1;
        if p.queries==p.swap {p.mode.identity+=4;}
        (!p.offline).then_some(p.mode)
    }
    fn write(&mut self,expected:Mode,x:usize,y:usize,line:&[u32])->usize{
        let mut p=self.0.borrow_mut();
        assert_eq!(expected,p.mode);
        assert!(!p.offline && y<expected.height && x+line.len()<=expected.width);
        p.calls+=1;
        let n=line.len()-usize::from(p.calls==p.short);
        let pos=11+expected.stride*y+x;
        p.pixels[pos..pos+n].copy_from_slice(&line[..n]);
        if p.calls==p.shift{p.mode.identity+=4;}
        n
    }
}
impl Display {
    fn new()->Self{
        let mode=Mode{width:1121,height:701,stride:1128,bytes:1128*701*4,identity:0x4000,format:Format::Rgb};
        Self(Rc::new(RefCell::new(Page{mode,pixels:vec![PAD;11+1128*701+19],
            calls:0,short:0,shift:0,queries:0,swap:0,offline:false})))
    }
    fn calls(&self)->usize{self.0.borrow().calls}
    fn blank(&self){
        let p=self.0.borrow();
        assert!(p.pixels[..11].iter().all(|&x|x==PAD));
        assert!(p.pixels[11+1128*701..].iter().all(|&x|x==PAD));
        for row in p.pixels[11..11+1128*701].chunks_exact(1128){
            assert!(row[..1121].iter().all(|&x|x==0));
            assert!(row[1121..].iter().all(|&x|x==PAD));
        }
    }
}
type Desk=Seat<Display>;
fn drain(q:&InputQueue)->Drain {Drain{feed:Feed::default(),audit:q.audit(),neutral:true}}
fn neutral()->Drain {drain(&InputQueue::new())}
fn fixture()->(Desk,Display,Delivery){
    let out=Display::new();
    let mut s=Seat::new(out.clone(),HZ,0).unwrap();
    let key=s.after_authentication(USER,1,neutral(),&HEAP_PIXELS).unwrap();
    (s,out,key)
}
fn batch(q:&mut InputQueue,codes:&[u8])->Vec<SequencedInput>{
    let mut d=Decoder::new();
    for &c in codes{
        if let Some(k)=d.push(c){q.push(InputEvent::Key(k));}
    }
    assert_eq!((d.malformed(),d.spurious_releases(),d.prefix_restarts()),(0,0,0));
    std::iter::from_fn(||q.pop_for(InputConsumer::Desktop)).collect()
}
fn reply(who:Owner)->Report{
    match who {
        Owner::Protection=>Report::Inhibited,
        Owner::Input=>Report::InputFlushed(neutral()),
        Owner::Files=>Report::FilesClosedAndReconciled,
        Owner::Intelligence=>Report::CachesAndRequestsGone,
        Owner::Keys=>Report::KeysRetired,
    }
}
fn finish(s:&mut Desk,now:u64){
    let jobs=s.take_requests().unwrap();
    assert_eq!(jobs[0].owner(),Owner::Protection);
    for task in jobs {
        let r=reply(task.owner());
        s.acknowledge(task,r,now).unwrap();
    }
    assert_eq!(s.phase(),Phase::Locked);
    assert_eq!(s.record(),Record{grants_revoked:1,display_blank:true,pending:0});
}
fn held(s:&mut Desk){
    assert_eq!(s.phase(),Phase::Quarantined);
    assert!(!s.attached());
    assert_eq!(s.capability_count(),0);
    assert!(matches!(s.after_authentication(USER,u64::MAX,neutral(),&HEAP_PIXELS),Err(Failed::Unavailable)));
}
#[test]
fn all_orders_require_the_last_owner(){
    let mut count=0;
    for a in 0..5 {
        for b in 0..4 {
            for c in 0..3 {
                for d in 0..2 {
                    let (mut s,out,key)=fixture();
                    s.lock(2).unwrap();
                    assert_eq!(s.phase(),Phase::Draining);
                    assert!(!s.attached());
                    assert_eq!(s.capability_count(),0);
                    let mut jobs=Vec::from(s.take_requests().unwrap());
                    assert!(s.take_requests().is_none());
                    let mut bits=31u8;
                    let writes=out.calls();
                    for n in [a,b,c,d,0]{
                        assert!(matches!(s.after_authentication(USER,2,neutral(),&HEAP_PIXELS),Err(Failed::Unavailable)));
                        assert_eq!(s.deliver(key,2,&[],neutral()),Err(Failed::Stale));
                        let j=jobs.remove(n);
                        let report=reply(j.owner());
                        assert_ne!(bits & j.owner() as u8,0);
                        bits^=j.owner() as u8;
                        assert_eq!(s.acknowledge(j,report,2),Ok(if jobs.is_empty(){Phase::Locked}else{Phase::Draining}));
                        assert_eq!(s.record().pending,bits);
                    }
                    assert_eq!(out.calls(),writes);
                    count+=1;
                }
            }
        }
    }
    assert_eq!(count,120);
    println!("OWNERS permutations=120 prefinal_denials=600 stale_denials=600");
}

#[test]
fn open_document_and_question_are_not_replayed(){
    let (mut s,out,key)=fixture();
    let home=out.0.borrow().pixels.clone();
    let mut q=InputQueue::new();
    let mut t=42;
    for (seq,want) in [(&[56,3,131,184][..],State::Ready),(&[30,158],State::Ready),(&[29,31,159,157],State::Question)]{
        let b=batch(&mut q,seq);
        assert_eq!(s.deliver(key,t,&b,drain(&q)),Ok(want));
        t+=5;
    }
    assert!(home!=out.0.borrow().pixels);
    let late=batch(&mut q,&[29,28,156,157]);
    assert!(!late.is_empty());
    s.lock(t).unwrap();
    out.blank();
    assert_eq!(s.deliver(key,t,&late,drain(&q)),Err(Failed::Stale));
    finish(&mut s,t+1);
    let new=s.after_authentication(USER,t+2,neutral(),&HEAP_PIXELS).unwrap();
    assert!(new!=key);
    let writes=out.calls();
    assert_eq!(s.deliver(key,u64::MAX,&late,drain(&q)),Err(Failed::Stale));
    assert_eq!(s.deliver(new,t+3,&[],neutral()),Ok(State::Ready));
    assert_eq!(writes,out.calls());
    assert!(home==out.0.borrow().pixels);
    assert_eq!(s.capability_count(),1);
    drop(s);
    out.blank();
    println!("HANDOVER pending_question=1 stale_commit=denied new_home=identical padding=preserved");
}

#[test]
fn only_the_built_in_account_can_enter(){
    let out=Display::new();
    let mut s=Desk::new(out.clone(),HZ,7).unwrap();
    out.blank();
    for u in [0,1,6,8,u64::MAX]{
        assert!(matches!(s.after_authentication(AccountId(u),7,neutral(),&HEAP_PIXELS),Err(Failed::Account)));
    }
    assert_eq!(s.phase(),Phase::Locked);
    assert_eq!(s.capability_count(),0);
    out.blank();
    s.after_authentication(USER,8,neutral(),&HEAP_PIXELS).unwrap();
    assert!(matches!(s.after_authentication(USER,9,neutral(),&HEAP_PIXELS),Err(Failed::Unavailable)));
    assert_eq!(s.capability_count(),1);
}

#[test]
fn vault_is_consumed_and_remount_rejects_old_grants(){
    let mut v=Vault::seed(7,&[("hello.txt",b"keep")]).unwrap();
    let grant=v.approve(Right::Read,"hello.txt").unwrap();
    assert_eq!(v.read(grant).unwrap().1,b"keep");
    let (version,_)=v.draft().unwrap();
    v.checkpoint(version,Some("draft")).unwrap();
    let bytes=v.image();
    v.retire();
    assert!(Vault::mount(8,&bytes).is_err());
    let mut next=Vault::mount(7,&bytes).unwrap();
    assert!(next.read(grant).is_err());
    assert_eq!(next.draft().unwrap().1.as_deref(),Some(&b"draft"[..]));
    let grant2=next.approve(Right::Read,"hello.txt").unwrap();
    assert_eq!(next.read(grant2).unwrap().1,b"keep");
    assert_eq!(next.image(),bytes);
}

#[test]
fn no_cross_seat_delivery_or_reset(){
    let (mut a,_,ka)=fixture();
    let (mut b,_,kb)=fixture();
    assert_eq!(a.deliver(kb,2,&[],neutral()),Err(Failed::Stale));
    assert_eq!(b.deliver(ka,2,&[],neutral()),Err(Failed::Stale));
    a.lock(3).unwrap();
    b.lock(4).unwrap();
    for q in a.take_requests().unwrap(){
        let r=reply(q.owner());
        assert_eq!(b.acknowledge(q,r,u64::MAX),Err(Failed::Stale));
        assert_eq!(b.record().pending,31);
    }
    finish(&mut b,4);
    assert_eq!(a.tick(HZ+3),Err(Failed::Clock));
    held(&mut a);
}

#[test]
fn any_missing_or_negative_owner_fails_closed(){
    for i in 0..5{
        for fail in [false,true]{
            let (mut s,out,_)=fixture();
            s.lock(2).unwrap();
            let mut jobs=Vec::from(s.take_requests().unwrap());
            let last=jobs.remove(i);
            for j in jobs{
                let r=reply(j.owner());
                assert_eq!(s.acknowledge(j,r,3),Ok(Phase::Draining));
            }
            assert_eq!(s.record().pending,last.owner() as u8);
            assert_eq!(s.tick(HZ+1),Ok(()));
            if fail{
                assert_eq!(s.acknowledge(last,Report::Failed,HZ+1),Err(Failed::Reset));
            }else{
                assert_eq!(s.tick(HZ+2),Err(Failed::Clock));
                let r=reply(last.owner());
                assert_eq!(s.acknowledge(last,r,HZ+3),Err(Failed::Stale));
            }
            held(&mut s);
            out.blank();
        }
    }
    println!("NEGATIVE omitted=5 declined=5 locked=10");
}

#[test]
fn wrong_owner_or_non_neutral_report_is_terminal(){
    for n in 0..5{
        let (mut s,_,_)=fixture();
        s.lock(2).unwrap();
        let j=Vec::from(s.take_requests().unwrap()).remove(n);
        let wrong=match j.owner(){
            Owner::Input=>Report::InputFlushed(Drain{neutral:false,..neutral()}),
            Owner::Keys=>Report::Inhibited,
            _=>Report::KeysRetired,
        };
        assert_eq!(s.acknowledge(j,wrong,3),Err(Failed::Reset));
        held(&mut s);
    }
}

#[test]
fn neutral_audit_must_still_match_on_admission(){
    for n in 0..3 {
        let (mut s,out,_)=fixture();
        s.lock(3).unwrap();
        finish(&mut s,4);
        let mut q=InputQueue::new();
        let _=batch(&mut q,&[30,158]);
        let d=match n{
            0=>Drain{neutral:false,..neutral()},
            1=>Drain{feed:Feed{mouse_resync:1,..Feed::default()},..neutral()},
            _=>drain(&q),
        };
        assert!(matches!(s.after_authentication(USER,4,d,&HEAP_PIXELS),Err(Failed::Input)));
        held(&mut s);
        out.blank();
    }
}

#[test]
fn clock_faults_never_extend_or_reopen(){
    for i in 0..4{
        let (mut s,out,key)=fixture();
        match i{
            0=>assert_eq!(s.lock(0),Err(Failed::Clock)),
            1=>assert_eq!(s.lock(u64::MAX-HZ+1),Err(Failed::Clock)),
            2=>assert_eq!(s.deliver(key,0,&[],neutral()),Err(Failed::Clock)),
            _=>{s.lock(9).unwrap();assert_eq!(s.tick(8),Err(Failed::Clock));}
        }
        out.blank();
        assert!(s.take_requests().is_some());
        held(&mut s);
    }
}

#[test]
fn failed_or_swapped_scanout_is_never_acknowledged(){
    for i in 0..8{
        let (mut s,out,_)=fixture();
        let before=out.calls();
        {
            let mut p=out.0.borrow_mut();
            match i{
                0=>p.offline=true,
                1=>p.mode.identity+=4,
                2..=4=>p.short=before+[1,702,1402][i-2],
                _=>p.shift=before+[1,702,1402][i-5],
            }
        }
        assert_eq!(s.lock(2),Err(Failed::Output));
        assert!(!s.record().display_blank);
        assert_eq!(out.calls()-before,[0,0,1,702,1402,1,702,1402][i]);
        assert!(s.take_requests().is_some());
        held(&mut s);
    }
    println!("OUTPUT absent=1 changed=1 short=3 swapped=3 held=8");
}

#[test]
fn new_display_during_open_or_while_locked_is_refused(){
    let out=Display::new();
    let mut s=Desk::new(out.clone(),HZ,1).unwrap();
    let n=out.calls();
    let q=out.0.borrow().queries;
    out.0.borrow_mut().swap=q+2;
    assert!(matches!(s.after_authentication(USER,2,neutral(),&HEAP_PIXELS),Err(Failed::Workspace)));
    assert_eq!(out.calls(),n);
    held(&mut s);
    let (mut s,out,_)=fixture();
    s.lock(3).unwrap();
    out.0.borrow_mut().mode.identity+=4;
    assert_eq!(s.tick(4),Err(Failed::Output));
    assert!(!s.record().display_blank);
    held(&mut s);
}

#[test]
fn input_loss_or_normal_exit_retires_every_grant(){
    let (mut s,out,key)=fixture();
    let d=Drain{feed:Feed{keyboard_error:1,..Feed::default()},..neutral()};
    assert_eq!(s.deliver(key,3,&[],d),Err(Failed::Workspace));
    out.blank();
    held(&mut s);
    let (mut s,out,key)=fixture();
    let mut q=InputQueue::new();
    for (i,code) in [&[29,16,144,157][..],&[],&[29,28,156,157]].into_iter().enumerate(){
        let b=batch(&mut q,code);
        assert_eq!(s.deliver(key,i as u64+2,&b,drain(&q)),Ok(if i<2{State::Question}else{State::Exited}));
    }
    assert_eq!(s.phase(),Phase::Draining);
    out.blank();
    finish(&mut s,5);
}
