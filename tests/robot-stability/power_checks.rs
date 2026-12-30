use sleep_model::{Host,Reason,Session,Phase,Supervisor,Aim,LossPoint,TARGET};
use sleep_model::trial::*;
use Phase::*;
use Supervisor::*;
const OLD:&[u8]=b"acknowledged";
const NEXT:&[u8]=b"pending change";
const PATH:[Phase;9]=[Flush,Quiesce,Barrier,Enter,Sleep,Timer,Display,Input,Mount];
fn cycle(aim:Aim,dirty:bool,fence:bool)->(Host,Session){
    let mut h=Host::locked(OLD,201).unwrap();
    assert!(h.blank_and_blocked() && h.isolated());
    assert_eq!(h.login(false).unwrap_err(),Reason::Denied);
    let session=h.login(true).unwrap();
    if dirty{h.exercise(&session,NEXT,fence).unwrap();}
    h.begin(&session,aim).unwrap();
    assert_eq!(h.phase(),Flush);
    assert!(!h.current(&session) && h.blank_and_blocked());(h,session)
}
fn reply(p:Phase)->Supervisor{
    match p{
        Timer=>Wake{elapsed:8000,independent:8000},
        Display=>Screen{width:TARGET.w,height:TARGET.h,pitch:TARGET.pitch},
        Input=>Neutral{keys:[0;8],mouse:[0;3]},
        _=>Ready,
    }
}
fn step(h:&mut Host)->Phase{
    let edge=h.request().unwrap();
    let next=h.advance(&edge,reply(h.phase())).unwrap();
    assert_eq!(h.advance(&edge,Ready),Err(Reason::WrongPhase));
    next
}
#[test]
fn complete_cycle_requires_fresh_session_and_disables_old_controls(){
    for (dirty,fence) in [(false,false),(true,false),(true,true)]{
        let (mut h,old)=cycle(Aim::Suspend,dirty,fence);
        for (i,phase) in PATH.into_iter().enumerate(){
            assert_eq!(h.phase(),phase);
            assert_eq!(h.login(true).unwrap_err(),Reason::WrongPhase);
            assert_eq!(h.exercise(&old,b"forbidden",true),Err(Reason::Locked));
            step(&mut h);
            assert!(h.blank_and_blocked());
            if i>=1{assert!(h.isolated());}
            assert_eq!(h.committed(),u64::from(dirty));
            assert!(h.matches_receipt());
        }
        assert_eq!(h.phase(),Locked);assert_eq!(h.time(),8201);
        assert_eq!(h.login(false).unwrap_err(),Reason::Denied);
        let new=h.login(true).unwrap();assert!(!h.current(&old));assert!(h.current(&new));
        assert_eq!(h.begin(&old,Aim::Shutdown),Err(Reason::Locked));
        let doc=h.fixture_status().unwrap();
        assert_eq!(doc.data.as_deref(),Some(if dirty{NEXT}else{OLD}));
        h.exercise(&new,b"after resume",true).unwrap();
        h.begin(&new,Aim::Shutdown).unwrap();
        for p in [Flush,Quiesce,Barrier,Enter]{assert_eq!(h.phase(),p);step(&mut h);}
        assert_eq!(h.phase(),Off);assert!(h.isolated() && h.matches_receipt());
        assert_eq!(h.fixture_status().unwrap().data.as_deref(),Some(&b"after resume"[..]));
        assert!(h.request().is_err());assert!(h.login(true).is_err());
    }
}
#[test]
fn every_failure_or_loss_remains_locked_and_the_last_receipt_survives(){
    let mut points=0;
    for aim in [Aim::Suspend,Aim::Shutdown]{
        let phases=if aim==Aim::Shutdown{4}else{PATH.len()};
        for n in 0..phases{for fail in [false,true]{
            let (mut h,s)=cycle(aim,true,true);
            for _ in 0..n{step(&mut h);}
            assert_eq!(h.phase(),PATH[n]);
            let token=h.request().unwrap();
            if fail{assert_eq!(h.advance(&token,Failed),Err(Reason::Service));}else{h.loss();}
            assert_eq!(h.phase(),Recovery);assert!(h.blank_and_blocked());
            assert_eq!(h.reason(),Some(if fail{Reason::Service}else{Reason::PowerLoss}));
            assert_eq!(h.committed(),u64::from(n>0));
            assert_eq!(h.fixture_status().unwrap().data.as_deref(),Some(if n>0{NEXT}else{OLD}));
            assert!(h.matches_receipt()&&!h.current(&s));assert!(h.login(true).is_err());
            assert_eq!(h.advance(&token,Ready),Err(Reason::WrongPhase));
            points+=1;
        }}
    }
    assert_eq!(points,26);
    println!("POWER_EDGES losses=13 faults=13 unsealed=0 lost_ack=0");
}
#[test]
fn uncertain_flush_never_enters_sleep_or_acknowledges_unknown_data(){
    let mut before=0;let mut after=0;let mut steps=0;
    for i in 0..=32{
        let (mut h,_)=cycle(Aim::Suspend,true,false);
        let event=h.request().unwrap();
        let r=h.advance(&event,Interrupted(i,LossPoint::Before));
        if r==Ok(Quiesce){steps=i;break;}
        assert_eq!(r,Err(Reason::Flush));assert_eq!(h.committed(),0);
    }
    assert!(steps>=12 && steps<32);
    for i in 0..steps{for loss in [LossPoint::Before,LossPoint::After,LossPoint::Partial]{
        let (mut h,s)=cycle(Aim::Suspend,true,true);
        let e=h.request().unwrap();
        assert_eq!(h.advance(&e,Interrupted(i,loss)),Err(Reason::Flush));
        assert_eq!(h.phase(),Recovery);assert!(h.blank_and_blocked() && !h.current(&s));
        assert_eq!(h.committed(),0);assert!(h.login(true).is_err());
        let doc=h.fixture_status().unwrap();
        match doc.tx{
            0=>{assert!(h.matches_receipt());assert_eq!(doc.data.as_deref(),Some(OLD));before+=1;}
            1=>{assert!(!h.matches_receipt());assert_eq!(doc.data.as_deref(),Some(NEXT));after+=1;}
            _=>panic!("unexpected image")
        }
        assert!(h.request().is_err());
    }}
    assert!(before>0&&after>0);assert_eq!(before+after,3*steps);
    println!("POWER_CUT operations={steps} prior={before} new_without_ack={after} partial=0");
}
#[test]
fn resume_validation_and_untrusted_timer_never_enable_a_session(){
    for (phase,data,reason) in [
        (Timer,Wake{elapsed:0,independent:0},Reason::Time),
        (Timer,Wake{elapsed:4000,independent:3999},Reason::Time),
        (Timer,Wake{elapsed:86_400_001,independent:86_400_001},Reason::Time),
        (Display,Screen{width:1280,height:720,pitch:1279},Reason::Display),
        (Display,Screen{width:1024,height:768,pitch:1024},Reason::Display),
        (Display,Screen{width:1280,height:720,pitch:1280},Reason::Display),
        (Input,Neutral{keys:[1;8],mouse:[0;3]},Reason::Input),
        (Input,Neutral{keys:[0;8],mouse:[1,0,0]},Reason::Input),
        (Flush,Wake{elapsed:9,independent:9},Reason::WrongPhase),
        (Sleep,Screen{width:1280,height:720,pitch:1312},Reason::WrongPhase),
        (Mount,Neutral{keys:[0;8],mouse:[0;3]},Reason::WrongPhase),
    ]{
        let (mut h,_)=cycle(Aim::Suspend,true,true);
        while h.phase()!=phase{step(&mut h);}
        let op=h.request().unwrap();
        assert_eq!(h.advance(&op,data),Err(reason));
        assert_eq!(h.phase(),Recovery);assert!(h.blank_and_blocked()&&h.matches_receipt());
        assert!(h.login(true).is_err());
    }
    let mut h=Host::locked(OLD,u64::MAX-5).unwrap();
    let session=h.login(true).unwrap();
    assert_eq!(h.exercise(&session,NEXT,true),Err(Reason::Time));
    h.begin(&session,Aim::Suspend).unwrap();
    while h.phase()!=Timer{step(&mut h);}
    let token=h.request().unwrap();
    assert_eq!(h.advance(&token,Wake{elapsed:6,independent:6}),Err(Reason::Time));
    assert!(h.blank_and_blocked() && h.matches_receipt());
}
#[test]
fn cross_host_request_and_partial_lock_cannot_complete_another_session(){
    let (mut a,old)=cycle(Aim::Suspend,true,true);
    let (mut b,_)=cycle(Aim::Shutdown,true,true);
    let token=a.request().unwrap();
    let other=b.request().unwrap();
    assert_eq!(b.advance(&token,Ready),Err(Reason::WrongPhase));
    assert_eq!(a.advance(&other,Ready),Err(Reason::WrongPhase));
    assert_eq!(b.advance(&other,Ready),Ok(Quiesce));assert!(!b.isolated());
    b.loss();assert_eq!(b.phase(),Recovery);assert!(!b.isolated());
    assert_eq!(a.advance(&token,Ready),Ok(Quiesce));assert!(!a.isolated());
    assert_eq!(step(&mut a),Barrier);assert!(a.isolated());
    while a.phase()!=Locked{step(&mut a);}
    let current=a.login(true).unwrap();
    assert_eq!(a.exercise(&old,NEXT,false),Err(Reason::Locked));
    assert_eq!(a.exercise(&current,&[1;4097],true),Err(Reason::Storage));
    a.exercise(&current,b"next",true).unwrap();
    assert_eq!(a.exercise(&current,b"repeat",true),Err(Reason::Busy));
    a.begin(&current,Aim::Suspend).unwrap();
    assert_eq!(a.advance(&token,Ready),Err(Reason::WrongPhase));
    assert_eq!(a.phase(),Flush);a.loss();
    assert_eq!(a.fixture_status().unwrap().data.as_deref(),Some(NEXT));
}
fn inventory()->Inventory{Inventory{catalog:1,profile:2,candidate:3,namespace:4,capacity:5,map:6,backup:7,recovery:8,change:9}}
fn prior()->Review{Review{matches:1,protected:false,trusted:true,consent:true,readonly:true,overlay:true,isolated:true,recovery_open:true,
    backup_verified:true,restore_rehearsed:true,rollback_ready:true,healthy:true,quiet:true}}
#[test]
fn every_inventory_binding_and_diskless_selection_is_explicit(){
    let base=inventory();
    for i in 0..9{
        let mut after=base;
        let v=match i{0=>&mut after.catalog,1=>&mut after.profile,2=>&mut after.candidate,3=>&mut after.namespace,4=>&mut after.capacity,
          5=>&mut after.map,6=>&mut after.backup,7=>&mut after.recovery,_=>&mut after.change};
        *v=0;
        assert_eq!(decide(after,after,prior()),Decision::Stop);
        assert_eq!(decide(base,after,prior()),Decision::Stop);
    }
    let empty=Inventory{namespace:0,capacity:0,map:0,backup:0,recovery:0,..base};
    let trial=Review{matches:0,backup_verified:false,recovery_open:false,restore_rehearsed:false,..prior()};
    assert_eq!(decide(empty,empty,trial),Decision::TrialProposal);
    assert_eq!(decide(empty,empty,Review{isolated:false,..trial}),Decision::Stop);
    assert_eq!(decide(empty,empty,Review{consent:false,..trial}),Decision::Stop);
    assert_eq!(decide(empty,empty,Review{overlay:false,..trial}),Decision::Stop);
    assert_eq!(decide(empty,empty,Review{readonly:false,..trial}),Decision::Stop);
    assert_eq!(decide(empty,empty,prior()),Decision::Stop);
    assert_eq!(decide(base,empty,trial),Decision::Stop);
}
#[test]
fn one_eligible_review_in_complete_prerequisite_matrix_and_no_write_path(){
    let mut proposals=0;let mut refused=0;
    for matches in [0,1,2,255]{for mask in 0..4096u32{
        let bit=|i:u32|mask&(1<<i)!=0;
        let v=Review{matches,protected:!bit(0),trusted:bit(1),consent:bit(2),readonly:bit(3),overlay:bit(4),
            isolated:bit(5),recovery_open:bit(6),backup_verified:bit(7),restore_rehearsed:bit(8),
            rollback_ready:bit(9),healthy:bit(10),quiet:bit(11)};
        let r=decide(inventory(),inventory(),v);
        if matches==1 && mask==4095{assert_eq!(r,Decision::SeparateInstallReview);proposals+=1;}
        else{assert_eq!(r,Decision::Stop);refused+=1;}
    }}
    assert_eq!((proposals,refused),(1,16383));
    println!("TRIAL_MATRIX combinations=16384 review=1 stop=16383 installs=0");
}
