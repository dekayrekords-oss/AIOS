use super::*;
use super::provider::fixtures::Issuer;
use publication::Loss;
use Clock::Trusted;

const FAMILY:Hash=[4;32];
const ORIGINAL:&[u8]=b"approved recovery baseline";
const NEW:&[u8]=&[7;3189];

struct Lab{root:Issuer,key:Issuer,second:Issuer}
impl Lab{
    fn new()->Self{Self{root:Issuer::fresh(),key:Issuer::fresh(),second:Issuer::fresh()}}
    fn initial(&self)->Supervisor{
        Supervisor::provision(FAMILY,self.root.pk,self.key.pk,11,4,ORIGINAL).unwrap()
    }
    fn rotate(&self)->Rotation{
        Rotation{family:FAMILY,from:self.key.pk,into:self.second.pk,epoch:2,issued:50,expires:700}
    }
    fn stage(&self,d:&mut Supervisor){
        let b=offer().bytes();
        d.stage(&b,&self.key.sign(&b),NEW,Trusted(100)).unwrap();
    }
}
fn offer()->Candidate{
    Candidate{family:FAMILY,key_epoch:1,version:14,issued:90,expires:600,min_schema:3,
        max_schema:5,trials:3,image:digest(NEW).unwrap(),size:NEW.len()as u32}
}
fn health()->Health{Health{running:offer().image,schema:4,init:true,display:true,input:true,files:true,services:true}}
fn reboot(a:&Supervisor)->Supervisor{Supervisor::restart(a.checkpoint(),&a.media()).unwrap()}
fn known(s:&mut Supervisor){
    assert_eq!(s.fallback(),Ok((0,11,digest(ORIGINAL).unwrap())));
}

#[test]
fn two_permitted_upgrades_alternate_and_read_back(){
    let lab=Lab::new();let mut x=lab.initial();let before=x.media();
    lab.stage(&mut x);
    assert_eq!(x.status(),Ok((11,14,1,Some(3))));
    assert_eq!(x.media().images[0],before.images[0]);
    assert_ne!(x.media().images[1],before.images[1]);
    known(&mut x);
    let permit=x.trial(Trusted(101)).unwrap();
    assert_eq!((permit.slot(),permit.version(),permit.image()),(1,14,offer().image));
    assert_eq!(x.status(),Ok((11,14,1,Some(2))));
    assert_eq!(x.finish(permit,health(),Trusted(117)),Ok(Disposition::Committed));
    let mut next=reboot(&x);
    assert_eq!(next.fallback(),Ok((1,14,offer().image)));
    assert_eq!(next.status(),Ok((14,14,1,None)));
    let sample=[8;4096];
    let m=Candidate{version:15,image:digest(&sample).unwrap(),size:4096,..offer()}.bytes();
    next.stage(&m,&lab.key.sign(&m),&sample,Trusted(123)).unwrap();
    let t=next.trial(Trusted(130)).unwrap();
    assert_eq!(t.slot(),0);
    assert_eq!(next.finish(t,Health{running:digest(&sample).unwrap(),..health()},Trusted(180)),Ok(Disposition::Committed));
    assert_eq!(reboot(&next).status(),Ok((15,15,1,None)));
}

#[test]
fn bounded_trials_are_consumed_before_return(){
    let lab=Lab::new();let mut d=lab.initial();lab.stage(&mut d);
    for i in (0..3).rev(){
        let permit=d.trial(Trusted(110)).unwrap();
        assert_eq!(d.status(),Ok((11,14,1,Some(i))));
        assert_eq!(d.trial(Trusted(110)).unwrap_err(),Error::Pending);
        d=reboot(&d);
        assert_eq!(d.finish(permit,health(),Trusted(111)),Err(Error::Stale));
        known(&mut d);
    }
    assert_eq!(d.trial(Trusted(125)).unwrap_err(),Error::Exhausted);
    assert_eq!(reboot(&d).status(),Ok((11,14,1,None)));
    let raw=offer().bytes();
    assert_eq!(d.stage(&raw,&lab.key.sign(&raw),NEW,Trusted(140)),Err(Error::Rollback));
    assert_eq!(d.trial(Trusted(150)).unwrap_err(),Error::NoTrial);
}

#[test]
fn envelope_lengths_bounds_scope_and_signatures(){
    let lab=Lab::new();let mut d=lab.initial();let raw=offer().bytes();let sig=lab.key.sign(&raw);
    assert_eq!(raw.len(),117);
    let before=d.media();
    for i in 0..raw.len(){
        assert!(d.stage(&raw[..i],&sig,NEW,Trusted(105)).is_err());
        let mut altered=raw.clone();altered[i]^=1;
        assert!(d.stage(&altered,&sig,NEW,Trusted(105)).is_err());
    }
    let mut long=raw.clone();long.push(0);
    assert_eq!(d.stage(&long,&lab.key.sign(&long),NEW,Trusted(105)),Err(Error::Format));
    for i in 0..64{
        let mut bad=sig;bad[i]^=1;
        assert_eq!(d.stage(&raw,&bad,NEW,Trusted(105)),Err(Error::Signature));
    }
    for (update,err) in [
        (Candidate{version:11,..offer()},Error::Rollback),
        (Candidate{version:10,..offer()},Error::Rollback),
        (Candidate{version:0,..offer()},Error::Format),
        (Candidate{family:[9;32],..offer()},Error::Scope),
        (Candidate{key_epoch:3,..offer()},Error::Key),
        (Candidate{max_schema:3,..offer()},Error::Schema),
        (Candidate{min_schema:5,..offer()},Error::Schema),
        (Candidate{min_schema:6,..offer()},Error::Format),
        (Candidate{min_schema:0,..offer()},Error::Format),
        (Candidate{expires:105,..offer()},Error::Expired),
        (Candidate{issued:106,..offer()},Error::Clock),
        (Candidate{expires:u64::MAX,..offer()},Error::Format),
        (Candidate{trials:0,..offer()},Error::Format),
        (Candidate{trials:4,..offer()},Error::Format),
        (Candidate{size:4097,..offer()},Error::Format),
        (Candidate{image:[6;32],..offer()},Error::Integrity)
    ]{
        let b=update.bytes();
        assert_eq!(d.stage(&b,&lab.key.sign(&b),NEW,Trusted(105)),Err(err));
    }
    assert_eq!(d.stage(&raw,&sig,&NEW[..64],Trusted(105)),Err(Error::Integrity));
    assert_eq!(d.stage(&raw,&sig,&[9;3189],Trusted(105)),Err(Error::Integrity));
    assert_eq!(d.stage(&raw,&lab.second.sign(&raw),NEW,Trusted(105)),Err(Error::Signature));
    assert_eq!(d.media().control,before.control);
    assert_eq!(d.media().images,before.images);
    println!("UP_ENVELOPE clipped=117 changed=117 trailers=1 signatures=64 signed_refusals=16");
}

#[test]
fn bound_health_and_expiry_revert(){
    for i in 0..12{
        let lab=Lab::new();let mut s=lab.initial();lab.stage(&mut s);
        let t=s.trial(Trusted(120)).unwrap();
        let mut h=health();let mut now=Trusted(125);
        match i{
            0=>h.init=false,1=>h.display=false,2=>h.files=false,3=>h.input=false,
            4=>h.services=false,5=>h.running=digest(ORIGINAL).unwrap(),6=>h.schema=3,
            7=>now=Clock::Unknown,8=>now=Trusted(119),9=>now=Trusted(120),
            10=>now=Trusted(301),_=>now=Trusted(600),
        }
        assert_eq!(s.finish(t,h,now),Ok(Disposition::Reverted));
        assert_eq!(reboot(&s).status(),Ok((11,14,1,None)));
        known(&mut s);
    }
    println!("UP_HEALTH refusals=12 promoted=0");
}

#[test]
fn clock_trust_and_inactive_corruption(){
    let lab=Lab::new();let mut d=lab.initial();
    let raw=offer().bytes();
    assert_eq!(d.stage(&raw,&lab.key.sign(&raw),NEW,Clock::Unknown),Err(Error::Clock));
    lab.stage(&mut d);
    let mut stale=reboot(&d);
    assert_eq!(stale.trial(Trusted(99)).unwrap_err(),Error::Clock);
    assert_eq!(stale.trial(Trusted(600)).unwrap_err(),Error::Expired);
    known(&mut stale);assert_eq!(stale.status(),Ok((11,14,1,None)));
    let old=d.media();
    let mut bad=old.clone();bad.images[1][5120]^=1;
    let mut test=Supervisor::restart(d.checkpoint(),&bad).unwrap();
    assert!(test.trial(Trusted(110)).is_err());
    known(&mut test);assert_eq!(test.status(),Ok((11,14,1,None)));
    let mut bad=old.clone();bad.images[0][1024]^=1;
    assert!(Supervisor::restart(d.checkpoint(),&bad).is_err());
    let mut bad=old;bad.control.truncate(600);
    assert!(matches!(Supervisor::restart(d.checkpoint(),&bad),Err(Error::Format)));
    let mut trial=reboot(&d);
    let handle=trial.trial(Trusted(130)).unwrap();
    trial.slots[1]=Disk::from_stable(&test.media().images[1]);
    assert_eq!(trial.finish(handle,health(),Trusted(140)),Ok(Disposition::Reverted));
    known(&mut trial);
}

#[test]
fn rotate_denies_decommissioned_key_and_old_media(){
    let lab=Lab::new();let mut d=lab.initial();lab.stage(&mut d);
    let permit=d.trial(Trusted(112)).unwrap();
    let old=d.media();
    let message=lab.rotate();
    let b=message.bytes();
    let root=lab.root.sign(&b);let fresh=lab.second.sign(&b);
    assert_eq!(d.rotate(message,&lab.key.sign(&b),&fresh,Trusted(120)),Err(Error::Signature));
    assert_eq!(d.rotate(message,&root,&lab.key.sign(&b),Trusted(120)),Err(Error::Signature));
    assert_eq!(d.rotate(message,&root,&fresh,Trusted(120)),Ok(()));
    assert_eq!(d.finish(permit,health(),Trusted(125)),Err(Error::Stale));
    assert!(matches!(Supervisor::restart(d.checkpoint(),&old),Err(Error::Rollback)));
    let mut now=reboot(&d);
    known(&mut now);
    assert_eq!(now.status(),Ok((11,14,2,None)));
    assert_eq!(now.rotate(message,&root,&fresh,Trusted(130)),Err(Error::Key));
    let retired=Rotation{from:lab.second.pk,into:lab.key.pk,epoch:3,..message};
    let retire=retired.bytes();
    assert_eq!(now.rotate(retired,&lab.root.sign(&retire),&lab.key.sign(&retire),Trusted(140)),Err(Error::Key));
    let next=Candidate{key_epoch:2,version:15,..offer()}.bytes();
    assert_eq!(now.stage(&next,&lab.key.sign(&next),NEW,Trusted(150)),Err(Error::Signature));
    now.stage(&next,&lab.second.sign(&next),NEW,Trusted(151)).unwrap();
    let permit=now.trial(Trusted(170)).unwrap();
    assert_eq!(now.finish(permit,health(),Trusted(200)),Ok(Disposition::Committed));
    assert_eq!(reboot(&now).status(),Ok((15,15,2,None)));
}

#[test]
fn cross_session_or_second_command_cannot_consume_permit(){
    let lab=Lab::new();let mut d=lab.initial();lab.stage(&mut d);
    let mut b=reboot(&d);
    let t=d.trial(Trusted(112)).unwrap();
    let foreign=b.trial(Trusted(112)).unwrap();
    assert_eq!(d.finish(foreign,health(),Trusted(130)),Err(Error::Stale));
    let body=offer().bytes();
    assert_eq!(d.stage(&body,&lab.key.sign(&body),NEW,Trusted(130)),Err(Error::Pending));
    d.cancel().unwrap();
    assert_eq!(d.finish(t,health(),Trusted(130)),Err(Error::Stale));
    assert_eq!(d.status(),Ok((11,14,1,None)));
    known(&mut d);
}

#[derive(Debug,Clone,Copy,Eq,PartialEq)]
enum Op{Write,Select,Debit,Promote,Fail,Rotate}

#[test]
fn every_observed_step_keeps_one_confirmed_image(){
    let lab=Lab::new();
    let bytes=offer().bytes();let sig=lab.key.sign(&bytes);
    let rotation=lab.rotate();let grant=lab.root.sign(&rotation.bytes());let proof=lab.second.sign(&rotation.bytes());
    for op in [Op::Write,Op::Select,Op::Debit,Op::Promote,Op::Fail,Op::Rotate] {
        let harness=|step,mode|{
            let mut s=lab.initial();
            if !matches!(op,Op::Write|Op::Select){lab.stage(&mut s);}
            let token=matches!(op,Op::Promote|Op::Fail|Op::Rotate).then(||s.trial(Trusted(109)).unwrap());
            let before=s.anchor.current.clone();
            let active=s.media().images[0].clone();
            if op==Op::Write{s.slots[1].arm(step,mode);}else{s.control.arm(step,mode);}
            let result=match op{
                Op::Write|Op::Select=>s.stage(&bytes,&sig,NEW,Trusted(110)),
                Op::Debit=>s.trial(Trusted(114)).map(|_|()),
                Op::Promote|Op::Fail=>s.finish(token.unwrap(),Health{files:op==Op::Promote,..health()},Trusted(126)).map(|_|()),
                Op::Rotate=>s.rotate(rotation,&grant,&proof,Trusted(115)),
            };
            let count=if op==Op::Write{s.slots[1].history.len()}else{s.control.history.len()};
            assert_eq!(s.media().images[0],active);
            let mut after=reboot(&s);
            assert!(after.trial.is_none() && after.anchor.intent.is_none());
            if after.fallback().unwrap().0==1{
                assert_eq!(op,Op::Promote);
                assert_eq!(after.fallback(),Ok((1,14,offer().image)));
            }else{known(&mut after);}
            (result,count,before,after.anchor.current)
        };
        let (clean,n,prior,complete)=harness(usize::MAX,Loss::Before);
        assert_eq!(clean,Ok(()));assert_ne!(prior,complete);assert!(n>=12);
        let mut old=0;let mut new=0;
        for index in 0..n{
            for loss in [Loss::Before,Loss::After,Loss::Prefix(17),Loss::Prefix(511),
                         Loss::Subset(0x15555),Loss::Subset(0x2aaaa)]{
                let (result,_,before,cold)=harness(index,loss);
                assert!(result.is_err(),"{op:?} {index} {loss:?}");
                assert_eq!(before,prior);
                if cold==prior{old+=1;}else{assert_eq!(cold,complete);new+=1;}
            }
        }
        assert!(old>0 && old+new==n*6);
        if op==Op::Write{assert_eq!(new,0);}else{assert!(new>0);}
        println!("UP_CUT operation={op:?} steps={n} prior={old} exact={new} split=0");
    }
}
