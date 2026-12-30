use super::*;
use crate::{provider::fixtures::Issuer,store::{Change,Store,DATA_LIMIT}};
use publication::Loss;
use std::{println,vec};

const APP:&str="org.meow.notes";
const SOURCE:Hash=[7;32];
const DOC:&[u8]=b"Keep this private document.\r\n";
const MIN:u32=UI|EVENTS;

fn trust(key:&Issuer)->Authority{Authority::provision(APP,key.pk,ALL).unwrap()}
fn sign(key:&Issuer,mut raw:Vec<u8>)->Vec<u8>{
    let sig=key.sign(&raw);
    raw.extend_from_slice(&sig);
    raw
}
fn package(key:&Issuer,version:u64,schema:u32,rights:u32)->Vec<u8>{
    sign(key,canonical(APP,version,schema,rights,SOURCE,b"opaque program").unwrap())
}
fn fresh(key:&Issuer)->Store{Store::empty(trust(key),17,DOC).unwrap()}
fn commit(s:&mut Store,blob:&[u8]){
    let ticket=s.preview(blob,SOURCE,|_|true).unwrap();
    s.confirm(ticket).unwrap();
}

#[test]
fn signature_and_public_metadata(){
    let key=Issuer::fresh();
    let blob=package(&key,9,1,ALL);
    let rule=trust(&key);
    let checked=rule.verify(&blob,SOURCE).unwrap();
    let card=checked.summary();
    assert_eq!(card.name,APP);
    assert_eq!((card.sdk,card.schema,card.version,card.rights),(1,1,9,ALL));
    assert_eq!(card.source,SOURCE);
    assert_eq!(card.payload,digest(b"opaque program").unwrap());
    assert_eq!(card.bundle,digest(&blob).unwrap());
    assert_eq!(card.publisher,digest(&key.pk).unwrap());
    assert_eq!(checked.contents(),b"opaque program");
    assert_eq!(digest(b"abc").unwrap(),[0xba,0x78,0x16,0xbf,0x8f,0x01,0xcf,0xea,0x41,0x41,0x40,
        0xde,0x5d,0xae,0x22,0x23,0xb0,0x03,0x61,0xa3,0x96,0x17,0x7a,0x9c,0xb4,0x10,0xff,0x61,0xf2,0x00,0x15,0xad]);
}

#[test]
fn no_unsigned_tail_or_truncated_object(){
    let key=Issuer::fresh();let rule=trust(&key);
    let raw=package(&key,1,1,MIN);
    for i in 0..raw.len(){
        assert!(rule.verify(&raw[..i],SOURCE).is_err());
        let mut bad=raw.clone();bad[i]^=1;
        assert!(rule.verify(&bad,SOURCE).is_err());
    }
    for mut suffix in [vec![0],vec![0;64],raw.clone()]{
        let mut bad=raw.clone();bad.append(&mut suffix);
        assert!(rule.verify(&bad,SOURCE).is_err());
    }
    println!("PACK_BYTES flips={} truncations={} tails=3",raw.len(),raw.len());
}

#[test]
fn publisher_identity_source_and_capability_ceiling(){
    let key=Issuer::fresh();let other=Issuer::fresh();
    let msg=package(&key,1,1,ALL);
    assert_eq!(trust(&other).verify(&msg,SOURCE).unwrap_err(),Error::Signature);
    assert_eq!(trust(&key).verify(&msg,[9;32]).unwrap_err(),Error::Origin);
    let other_app=Authority::provision("other.notes",key.pk,ALL).unwrap();
    assert_eq!(other_app.verify(&msg,SOURCE).unwrap_err(),Error::Origin);
    let limited=Authority::provision(APP,key.pk,MIN).unwrap();
    assert_eq!(limited.verify(&msg,SOURCE).unwrap_err(),Error::Permission);
    let mut malformed=canonical(APP,2,1,ALL,SOURCE,b"bundle").unwrap();
    malformed[62]^=2;
    assert_eq!(trust(&key).verify(&sign(&key,malformed),SOURCE).unwrap_err(),Error::Integrity);
    for (at,val,why) in [(8,0,Error::Format),(10,2,Error::Unsupported),(12,3,Error::Unsupported),
                         (16,0,Error::Format),(24,0x80,Error::Permission),(94,b'/',Error::Format)]{
        let mut raw=canonical(APP,1,1,ALL,SOURCE,b"app").unwrap();raw[at]=val;
        assert_eq!(trust(&key).verify(&sign(&key,raw),SOURCE).unwrap_err(),why);
    }
}

#[test]
fn bounded_names_and_payloads(){
    let key=Issuer::fresh();
    for s in ["","notnamespaced","A.b","a..b","a.b.","a/b.c","a.\0b","a.3b","../test","a.\u{ff0e}b","x.y:z"]{
        assert!(Authority::provision(s,key.pk,ALL).is_err());
        assert!(canonical(s,1,1,ALL,SOURCE,b"x").is_err());
    }
    assert!(Authority::provision(APP,[0;32],ALL).is_err());
    assert!(Authority::provision(APP,key.pk,ALL+1).is_err());
    let name=std::format!("a.{}","z".repeat(62));
    let body=vec![99;MAX_PAYLOAD];
    let msg=sign(&key,canonical(&name,1,1,ALL,SOURCE,&body).unwrap());
    assert_eq!(msg.len(),MAX_BUNDLE);
    let rule=Authority::provision(&name,key.pk,ALL).unwrap();
    assert_eq!(rule.verify(&msg,SOURCE).unwrap().contents(),body);
    assert!(canonical(&std::format!("{name}x"),1,1,ALL,SOURCE,b"a").is_err());
    assert!(canonical(APP,1,1,ALL,SOURCE,b"").is_err());
    assert!(canonical(APP,1,1,ALL,SOURCE,&vec![12;MAX_PAYLOAD+1]).is_err());
    assert!(Store::empty(rule.clone(),1,&vec![1;DATA_LIMIT+1]).is_err());
    let mut store=Store::empty(rule,1,&[2;DATA_LIMIT]).unwrap();
    commit(&mut store,&msg);
    assert_eq!(store.data().unwrap(),[2;DATA_LIMIT]);
}

#[test]
fn exact_consent_single_use_disconnected_and_foreign(){
    let key=Issuer::fresh();
    let original=package(&key,1,1,MIN);
    let mut a=fresh(&key);let mut b=fresh(&key);
    let prior=a.medium().to_vec();
    assert_eq!(a.preview(&original,SOURCE,|_|false).unwrap_err(),Error::Stale);
    let ticket=a.preview(&original,SOURCE,|_|true).unwrap();a.cancel();
    assert_eq!(a.confirm(ticket),Err(Error::Stale));
    let left=a.preview(&original,SOURCE,|_|true).unwrap();
    let right=b.preview(&original,SOURCE,|_|true).unwrap();
    assert_eq!(b.confirm(left),Err(Error::Stale));
    assert_eq!(b.confirm(right),Err(Error::Stale));
    let old=a.preview(&original,SOURCE,|_|true).unwrap();
    let new=a.preview(&original,SOURCE,|_|true).unwrap();
    assert_eq!(a.confirm(old),Err(Error::Stale));
    assert_eq!(a.confirm(new),Err(Error::Stale));
    let ticket=a.preview(&original,SOURCE,|_|true).unwrap();
    assert!(a.preview(&original,[0;32],|_|panic!()).is_err());
    assert_eq!(a.confirm(ticket),Err(Error::Stale));
    assert_eq!(a.medium(),prior);assert_eq!(b.medium(),prior);
}

#[test]
fn uninstall_keeps_data_floor_and_removed_rights(){
    let key=Issuer::fresh();let mut s=fresh(&key);
    let first=package(&key,4,1,ALL);
    let ticket=s.preview(&first,SOURCE,|v|{
        assert_eq!((v.owner,v.previous,v.change),(17,0,Change::Install));
        assert_eq!((v.new.version,v.new.rights,v.data_bytes),(4,ALL,DOC.len()));
        !v.migration
    }).unwrap();
    assert!(s.installed().unwrap().is_none());
    s.confirm(ticket).unwrap();
    let next=package(&key,6,2,MIN);
    let ticket=s.preview(&next,SOURCE,|v|v.change==Change::Upgrade && v.previous==4 && v.migration).unwrap();
    s.confirm(ticket).unwrap();
    assert_eq!(s.schema().unwrap(),2);assert_eq!(s.data().unwrap(),DOC);
    assert_eq!(s.installed().unwrap().unwrap().summary().version,6);
    assert_eq!(s.preview(&package(&key,7,1,MIN),SOURCE,|_|true).unwrap_err(),Error::Migration);
    let t=s.preview_removal(|card|card.change==Change::Remove && card.new.version==6).unwrap();
    s.confirm(t).unwrap();
    let mut cold=Store::mount(trust(&key),17,s.checkpoint(),s.medium()).unwrap();
    assert!(cold.installed().unwrap().is_none());
    assert_eq!(cold.floor().unwrap(),6);assert_eq!(cold.data().unwrap(),DOC);
    let old=cold.medium().to_vec();
    for v in [1,4,5,6] {
        assert_eq!(cold.preview(&package(&key,v,2,MIN),SOURCE,|_|panic!()).unwrap_err(),Error::Rollback);
    }
    assert_eq!(cold.preview(&package(&key,7,2,MIN|READ_SELECTED),SOURCE,|_|panic!()).unwrap_err(),Error::Permission);
    assert_eq!(old,cold.medium());
    commit(&mut cold,&package(&key,7,2,MIN));
    assert_eq!(cold.generation().unwrap(),5);
    assert_eq!(cold.data().unwrap(),DOC);
}

#[test]
fn trusted_head_excludes_replaced_old_or_foreign_copy(){
    let key=Issuer::fresh();let mut s=fresh(&key);
    let before=s.medium().to_vec();
    let old=s.checkpoint();
    commit(&mut s,&package(&key,3,1,ALL));
    let current=s.checkpoint();
    assert!(matches!(Store::mount(trust(&key),17,current.clone(),&before),Err(Error::Rollback)));
    assert!(matches!(Store::mount(trust(&key),17,old,s.medium()),Err(Error::Rollback)));
    assert!(matches!(Store::mount(trust(&key),18,current.clone(),s.medium()),Err(Error::Owner)));
    assert!(matches!(Store::mount(trust(&Issuer::fresh()),17,current.clone(),s.medium()),Err(Error::Origin)));
    let mut bad=s.medium().to_vec();bad[5120]^=1;
    assert!(Store::mount(trust(&key),17,current.clone(),&bad).is_err());
    assert!(Store::mount(trust(&key),17,current,&bad[..500]).is_err());
    assert_eq!(s.data().unwrap(),DOC);
}

#[test]
fn interruption_at_every_install_migration_and_removal_step(){
    let key=Issuer::fresh();let mut base=fresh(&key);
    let large=vec![113;MAX_PAYLOAD];
    for phase in 1..=3 {
        let blob=sign(&key,canonical(APP,phase,phase.min(2) as u32,MIN,SOURCE,&large).unwrap());
        let prior=base.medium().to_vec();
        let recovery=base.checkpoint();
        let prepare=|store:&mut Store| if phase==3{store.preview_removal(|_|true).unwrap()}
                                    else{store.preview(&blob,SOURCE,|_|true).unwrap()};
        let mut good=Store::mount(trust(&key),17,recovery.clone(),&prior).unwrap();
        let t=prepare(&mut good);
        good.interrupt(usize::MAX,Loss::Before);good.confirm(t).unwrap();
        let stages=good.history();assert!(stages>=14);
        let mut stayed=0;let mut advanced=0;
        for step in 0..stages{
            for how in [Loss::Before,Loss::After,Loss::Prefix(173),Loss::Subset(0x55555)]{
                let mut trial=Store::mount(trust(&key),17,recovery.clone(),&prior).unwrap();
                let ticket=prepare(&mut trial);
                trial.interrupt(step,how);
                assert_eq!(trial.confirm(ticket),Err(Error::Recovery));
                assert_eq!(trial.data(),Err(Error::Recovery));
                let cold=Store::mount(trust(&key),17,trial.checkpoint(),trial.medium()).unwrap();
                let generation=cold.generation().unwrap();
                if generation==phase{stayed+=1;}else{assert_eq!(generation,phase+1);advanced+=1;}
                let exact=if generation==phase{&base}else{&good};
                assert_eq!(cold.floor(),exact.floor());
                assert_eq!(cold.schema(),exact.schema());
                assert_eq!(cold.data().unwrap(),DOC);
                assert_eq!(cold.installed().unwrap().map(|b|b.summary().clone()),
                           exact.installed().unwrap().map(|b|b.summary().clone()));
                assert_eq!(&trial.medium()[18*512..],&prior[18*512..]);
            }
        }
        assert!(stayed>0 && advanced>0 && stayed+advanced==4*stages);
        println!("PACK_CUT phase={phase} steps={stages} old={stayed} new={advanced} partial=0");
        base=good;
    }
}
