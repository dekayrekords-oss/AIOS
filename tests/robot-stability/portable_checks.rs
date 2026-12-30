use aios_ps2kbd::{Decoder,InputEvent as E,InputAudit as A,MouseButton,InputQueue,InputConsumer,SequencedInput as Event,INPUT_QUEUE_CAPACITY};
use desktop_apps::notes_client::{Home,Issue,Destination};
use aios_vfs::selected::Right;
use work_input::Handoff;
use work_shell::{Input as I,W,H};
use vault::{Vault,DRAFT};
use publication::Loss;
fn delta(dx:i32,dy:i32)->E{E::PointerMove{dx,dy}}
fn edge(pressed:bool)->E{E::Button{button:MouseButton::Left,pressed}}
fn batch(q:&mut InputQueue,events:&[E])->(Vec<Event>,A){
    for &e in events{q.push(e);}
    let v=std::iter::from_fn(||q.pop_for(InputConsumer::Desktop)).collect();
    (v,q.audit())
}
fn closed(h:&mut Handoff){
    assert!(h.blocked());
    assert_eq!(h.next().unwrap().input,Some(I::Disconnect));
    h.interrupt();
    assert!(h.next().is_none());
    assert!(!h.accept(&[],A::default()));
    assert!(h.next().is_none());
}
fn reject(h:&mut Handoff,v:&[Event],a:A){
    let pos=h.position();
    assert!(!h.accept(v,a));
    closed(h);
    assert_eq!(h.position(),pos);
}
#[test]
fn sealed_start(){
    let valid=A{issued:19,retired:3,lost:2,state_lost:1,shell:2,direct:4,desktop:8,..A::default()};
    let mut h=Handoff::attach(valid).unwrap();
    assert!(h.accept(&[],valid));assert!(h.next().is_none());
    assert!(h.accept(&[Event{sequence:20,event:delta(10,52)}],A{issued:20,desktop:9,..valid}));
    assert_eq!(h.next().unwrap().sequence,20);
    for bad in [A{issued:20,..valid},A{issued:18,..valid},A{exhausted:true,..valid},
        A{state_lost:3,..valid},A{retired:u64::MAX,..valid},A{issued:u64::MAX,shell:u64::MAX,..A::default()}]{
        assert!(Handoff::attach(bad).is_none());
    }
    let a=A{issued:u64::MAX-1,desktop:u64::MAX-1,..A::default()};
    let mut h=Handoff::attach(a).unwrap();
    reject(&mut h,&[Event{sequence:u64::MAX,event:edge(true)}],A{issued:u64::MAX,desktop:u64::MAX,..a});
}
#[test]
fn keyboard_and_pointer(){
    let mut q=InputQueue::new();
    q.push(delta(18,14));
    q.pop_for(InputConsumer::Shell).unwrap();
    let mut h=Handoff::attach(q.audit()).unwrap();
    let mut d=Decoder::new();
    let keys:Vec<_>=[0x1e,0x1e,0x9e,0x2a,0x1e,0x9e,0xaa].into_iter()
        .map(|x|E::Key(d.push(x).unwrap())).collect();
    let (v,a)=batch(&mut q,&keys);
    assert!(h.accept(&v,a));
    for (i,input) in [Some(I::Press(97,0)),None,None,None,Some(I::Press(65,1)),None,None].into_iter().enumerate(){
        let t=h.next().unwrap();
        assert_eq!((t.sequence,t.input),(i as u64+2,input));
    }
    for (e,wanted) in [(delta(5,9),I::Pointer(5,9,false)),(edge(true),I::Pointer(5,9,true)),
        (delta(i32::MIN,i32::MAX),I::Pointer(0,H as i32-1,true)),(delta(i32::MAX,i32::MIN),I::Pointer(W as i32-1,0,true)),
        (edge(false),I::Pointer(W as i32-1,0,false))]{
        let (v,a)=batch(&mut q,&[e]);
        assert!(h.accept(&v,a));
        assert_eq!(h.next().unwrap().input,Some(wanted));assert!(h.next().is_none());
    }
    h.interrupt();closed(&mut h);
}
#[test]
fn exhaustive_positions(){
    assert_eq!(INPUT_QUEUE_CAPACITY,64);
    for n in 1..=64 {
        let mut q=InputQueue::new();
        let (v,a)=batch(&mut q,&vec![delta(1,1);n]);
        let mut h=Handoff::attach(A::default()).unwrap();
        assert!(h.accept(&v,a));
        for i in 1..=n {
            let t=h.next().unwrap();assert_eq!(t.sequence,i as u64);
            assert_eq!(t.input,Some(I::Pointer(i as i32,i as i32,false)));
        }
        assert!(h.next().is_none());
        reject(&mut h,&v,a);
        for i in 0..n {
            for corrupt in 0..4{
                let mut damaged=v.clone();
                match corrupt{
                    0=>damaged[i].sequence-=1,1=>damaged[i].sequence+=1,
                    2=>damaged[i].event=edge(false),
                    _=>damaged[i].event=E::Button{button:MouseButton::Right,pressed:true},
                }
                reject(&mut Handoff::attach(A::default()).unwrap(),&damaged,a);
            }
        }
    }
    println!("PORTABLE capacity=64 invalid_positions=8320 prefix_delivery=0");
}
#[test]
fn counters_and_omissions(){
    let mut q=InputQueue::new();
    let (v,a)=batch(&mut q,&[delta(1,0),edge(true),edge(false)]);
    for bad in [A{exhausted:true,..a},A{retired:1,..a},A{direct:1,..a},A{issued:4,..a},
        A{state_lost:1,..a},A{shell:1,..a},A{lost:1,..a},A{desktop:2,..a}]{
        reject(&mut Handoff::attach(A::default()).unwrap(),&v,bad);
    }
    for bad in [&v[..0],&v[..1],&v[1..],&v[..2]]{reject(&mut Handoff::attach(A::default()).unwrap(),bad,a);}
    let mut h=Handoff::attach(A::default()).unwrap();
    assert!(h.accept(&v,a));let _=h.next().unwrap();
    reject(&mut h,&[],a);
    let mut dup=v.clone();dup[2].event=edge(true);
    reject(&mut Handoff::attach(A::default()).unwrap(),&dup,a);
    let mut h=Handoff::attach(A::default()).unwrap();
    assert!(h.accept(&v,a));h.interrupt();closed(&mut h);
}
#[test]
fn losses_and_foreign_routes(){
    for source in [InputConsumer::Shell,InputConsumer::Direct]{
        let mut q=InputQueue::new();let mut h=Handoff::attach(q.audit()).unwrap();
        q.push(edge(true));q.pop_for(source).unwrap();
        let (v,a)=batch(&mut q,&[delta(2,2)]);reject(&mut h,&v,a);
    }
    for event in [delta(1,1),edge(true)]{
        let mut q=InputQueue::new();
        let (v,a)=batch(&mut q,&[event;65]);
        assert_eq!((a.lost,v.len()),(1,64));
        reject(&mut Handoff::attach(A::default()).unwrap(),&v,a);
    }
    let too_many:Vec<_>=(1..=65).map(|sequence|Event{sequence,event:delta(1,1)}).collect();
    reject(&mut Handoff::attach(A::default()).unwrap(),&too_many,A{issued:65,desktop:65,..A::default()});
}
#[test]
fn rotate_between_complete_turns(){
    let mut v=Vault::seed(14,&[("main.txt",b"hello"),("next.txt",b"fixed")]).unwrap();
    let before=v.image();let old=v.approve(Right::Read,"main.txt").unwrap();
    v.release(old).unwrap();assert!(v.release(old).is_err());
    let mut peak=0;
    for serial in 1..=2048u64{
        let grant=v.approve(Right::Read,"main.txt").unwrap();
        assert!(v.read(old).is_err());
        assert_eq!(v.read(grant).unwrap().1,b"hello");v.release(grant).unwrap();
        assert_eq!(v.checkpoint(serial,Some(&format!("draft {serial}"))),Ok(serial+1));
        let ops=v.count(DRAFT);assert!(ops>0 && ops<100);peak=peak.max(ops);
        assert_eq!(v.complete_turn(),Ok(ops));
        assert_eq!(v.count(DRAFT),0);
        assert_eq!(v.complete_turn(),Ok(0));
    }
    let image=v.image();assert_eq!(before[..DRAFT],image[..DRAFT]);
    assert!(Vault::mount(15,&image).is_err());
    let mut v=Vault::mount(14,&image).unwrap();
    assert_eq!(v.draft().unwrap(),(2049,Some(b"draft 2048".to_vec())));
    assert!(v.read(old).is_err());assert_eq!(v.checkpoint(1,None),Err(Issue::Changed));
    let g=v.approve(Right::Read,"main.txt").unwrap();
    let (f,_)=v.read(g).unwrap();v.release(g).unwrap();
    let w=v.approve(Right::Replace,"main.txt").unwrap();
    v.store(w,Destination::Replace(f.revision),"new").unwrap();
    let stable=v.image();assert!(v.complete_turn().unwrap()>0);assert_eq!(stable,v.image());
    let mut v=Vault::mount(14,&stable).unwrap();
    let g=v.approve(Right::Read,"main.txt").unwrap();assert_eq!(v.read(g).unwrap().1,b"new");
    assert_eq!(stable[1..],image[1..]);
    println!("ROTATE turns=2048 peak={peak} stale_grants=2048 neighbors=intact");
}
#[test]
fn preserve_fault_trace(){
    let mut v=Vault::seed(14,&[("a",b"abc")]).unwrap();
    v.checkpoint(1,Some("original")).unwrap();
    let mut before=v.count(DRAFT);assert_ne!(before,0);
    v.arm(0,0,Loss::Before);
    assert_eq!(v.complete_turn(),Err(Issue::Pending));assert_eq!(v.count(DRAFT),before);
    let mut v=Vault::seed(15,&[]).unwrap();
    v.arm(DRAFT,0,Loss::Before);
    assert_eq!(v.checkpoint(1,Some("unknown")),Err(Issue::Uncertain));
    before=v.count(DRAFT);assert_ne!(before,0);
    assert_eq!(v.complete_turn(),Err(Issue::Uncertain));assert_eq!(v.count(DRAFT),before);
    assert_eq!(Vault::mount(15,&v.image()).unwrap().draft().unwrap(),(1,None));
}

#[test]
fn require_retirement_and_valid_mount(){
    use publication::{Disk,Options};
    let mut disk=Disk::format(None);
    assert!(disk.retired() && !disk.can_trim_trace());
    disk.recover().unwrap();
    assert!(disk.retired() && disk.can_trim_trace());
    let first=disk.token().unwrap();
    disk.commit(first,1,b"complete",Options::default()).unwrap();
    assert!(disk.retired() && disk.can_trim_trace());
    let stable=disk.stable().to_vec();
    disk.arm(0,Loss::Before);
    assert!(!disk.can_trim_trace());
    let token=disk.token().unwrap();
    assert!(disk.commit(token,2,b"interrupted",Options::default()).is_err());
    assert!(disk.token().is_err() && !disk.can_trim_trace());
    assert_eq!(disk.stable(),stable);
    let mut remount=Disk::from_stable(&stable);
    assert!(!remount.can_trim_trace());
    assert_eq!(remount.recover().unwrap().data.unwrap(),b"complete");
    assert!(remount.can_trim_trace());
}
