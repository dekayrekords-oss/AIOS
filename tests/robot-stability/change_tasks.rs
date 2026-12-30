//! Host-only trusted review rehearsal on an isolated authority and media.
use aios_bus::m2::{LlmRequest,LlmResponse,NO_STOP_TOKEN,RESP_STATUS_DONE};
use aios_gguf::fixture::{status as export, STATUS_BYTES};
use aios_text_render::{PixelFormat,Surface};
use aios_vfs::selected::{Grant,Right};
use change_preview::{Operation,Problem,Question,WIDTH,HEIGHT,MAX_AGE};
use decisions::Advice;
use desktop_apps::notes_client::{Destination,Editor,Home};
use project_reader::{Assist,Citation,Evidence,Inspector,Topic};
use publication::Loss;
use std::{cell::Cell,io::Write,time::Instant};
use vault::{Vault,Image,review::{Review,Audit,Painted,Outcome,Key}};
include!("status_core.rs");
include!("status_fixture.rs");
include!("project_topic.rs");

const CASES:&str=include_str!("project_cases.tsv");
const USER:u64=61;
const LEAF:&str="notes.txt";
const NEAR:&[u8]=b"No access to the adjoining document.";
const OLD:&str="Project notes\r\nKeep the last complete frame while the next one loads.\r\nEntry closed.";
const NEW:&str="Use the newest complete frame. Skip partial updates.";

fn response(q:Question,choice:Option<u8>)->[u8;40]{
    let a=Advice{request_id:q.request_id(),deadline_ms:q.deadline(),option_count:2,
        selected:choice,score_millionths:1_000_000,margin_millionths:999_999};
    assert!(!a.grants_execution());
    a.encode().unwrap()
}

fn access(v:&mut Vault,name:&str)->(Grant,Grant) {
    (v.approve(Right::Read,name).unwrap(),v.approve(Right::Replace,name).unwrap())
}
fn seed(name:&str,text:&str)->Vault {
    Vault::seed(USER,&[(name,text.as_bytes()),("outside.txt",NEAR)]).unwrap()
}
fn contents(v:&mut Vault,name:&str)->String {
    let r=v.approve(Right::Read,name).unwrap();
    String::from_utf8(v.read(r).unwrap().1).unwrap()
}
fn ask(v:&mut Vault,r:Grant,s:&mut Inspector,q:&str)->Evidence {
    let mut view=v.inspect().unwrap();
    let id=s.add(&mut view,r,||false).unwrap();
    s.ask(&mut view,id,q,Assist::Local(topic),||false).unwrap()
}
fn prepared(v:&mut Vault,s:&Inspector,r:Grant,w:Grant,cite:&Citation,new:&str)->Review{
    let mut d=Review::default();
    let q=d.invite(v,s,r,w,cite,10).unwrap();
    d.suggest(v,s,cite,&response(q,Some(1)),new,11).unwrap();
    d
}
fn paint(d:&mut Review,v:&mut Vault,s:&Inspector,name:Option<&str>)->Painted {
    let stride=WIDTH+7;
    let mut raw=vec![0x85924462u32;stride*HEIGHT+11];
    let mut frame=Surface::new(&mut raw,WIDTH,HEIGHT,stride,PixelFormat::GOP_BGR).unwrap();
    let receipt=d.draw(v,s,&mut frame,15).unwrap();
    assert!(raw[..WIDTH].iter().any(|&x|x!=0x85924462));
    for row in raw[..stride*HEIGHT].chunks(stride){
        assert_eq!(row[WIDTH..],[0x85924462;7]);
    }
    assert_eq!(raw[stride*HEIGHT..],[0x85924462;11]);
    if let Some(stem)=name {
        let exe=std::env::current_exe().unwrap();
        let mode=if cfg!(debug_assertions){"checked"}else{"optimized"};
        let mut file=std::fs::OpenOptions::new().create_new(true).write(true)
            .open(exe.with_file_name(format!("review-{stem}-{mode}.bgrx"))).unwrap();
        let mut buf=Vec::with_capacity(WIDTH*HEIGHT*4);
        for row in raw[..stride*HEIGHT].chunks(stride){
            for v in &row[..WIDTH] {buf.extend_from_slice(&v.to_le_bytes());}
        }
        file.write_all(&buf).unwrap();file.sync_all().unwrap();
    }
    receipt
}
fn save(d:&mut Review,v:&mut Vault,s:&Inspector,p:Painted)->Audit{
    assert!(p.last());
    let Outcome::Saved(a)=d.choose(v,s,p,Key::CtrlEnter,20).unwrap() else{panic!("uncommitted")};
    assert!(!d.pending());
    a
}
fn assert_recovery(image:&Image,name:&str,new:&str,old:&str,want:Audit) {
    assert!(Vault::mount(USER+1,image).is_err());
    let mut v=Vault::mount(USER,image).unwrap();
    let (r,w)=access(&mut v,name);
    let (f,bytes)=v.read(r).unwrap();
    assert_eq!(bytes,new.as_bytes());
    assert_eq!(v.review_audit(r,w).unwrap(),Some(want));
    let mut d=Review::default();let s=Inspector::default();
    d.restore(&mut v,r,w,5).unwrap();
    let page=paint(&mut d,&mut v,&s,None);
    let undo=save(&mut d,&mut v,&s,page);
    assert_eq!((undo.operation,undo.parent,undo.generation),(Operation::Restore,want.generation,want.generation+1));
    assert_ne!(undo.request,want.request);
    let (r,w)=access(&mut v,name);
    let (fresh,bytes)=v.read(r).unwrap();
    assert_eq!(bytes,old.as_bytes());
    assert!(fresh.revision.same_object(f.revision));
    assert_ne!(fresh.revision,f.revision);
    assert_eq!(v.review_audit(r,w).unwrap(),Some(undo));
    assert_eq!(d.restore(&mut v,r,w,23),Err(Problem::Unavailable));
    let final_image=v.image();
    let mut reopened=Vault::mount(USER,&final_image).unwrap();
    let (r,w)=access(&mut reopened,name);
    assert_eq!(reopened.review_audit(r,w).unwrap(),Some(undo));
    assert_eq!(contents(&mut reopened,name),old);
    assert_eq!(&image[1..],&final_image[1..]);
}

#[test]
fn review_frozen_one_hundred_with_cold_archive_and_restore(){
    let (mut kept,mut excluded,mut saved)=(0,0,0);
    let mut reasons=std::collections::BTreeMap::new();
    let mut elapsed=vec![];
    for row in CASES.lines().skip(1) {
        let [case,leaf,q,encoded,want,outcome]:[&str;6]=row.split('\t').collect::<Vec<_>>().try_into().unwrap();
        let old=encoded.replace("\\r","\r").replace("\\n","\n");
        let mut v=seed(leaf,&old);
        let original=v.image();
        let (read,write)=access(&mut v,leaf);
        let mut idx=Inspector::default();
        let now=Instant::now();
        let answer=ask(&mut v,read,&mut idx,q);
        assert_eq!(answer.location(),(17,"Projects",leaf));
        *reasons.entry(outcome).or_insert(0usize)+=1;
        if outcome=="abstain" {
            assert_eq!(want,"-");assert!(answer.abstained());
            assert_eq!(v.image(),original);assert_eq!(v.count(0),0);
            excluded+=1;continue;
        }
        let quote=&answer.citations()[0];
        let line=want.split(',').next().unwrap().parse::<usize>().unwrap();
        assert_eq!(quote.line(),line);
        let offset=old.split_inclusive('\n').take(line-1).map(str::len).sum::<usize>();
        let end=offset+old.lines().nth(line-1).unwrap().len();
        let line_text=format!("Updated {case} · verified");
        let expected=format!("{}{}{}",&old[..offset],line_text,&old[end..]);
        let mut d=prepared(&mut v,&idx,read,write,quote,&line_text);
        let page=paint(&mut d,&mut v,&idx,None);
        elapsed.push(now.elapsed().as_nanos());
        assert_eq!((v.count(0),v.save_receipts()),(0,0));assert_eq!(v.image(),original);
        if outcome=="accept" {
            let a=save(&mut d,&mut v,&idx,page);
            assert_eq!((a.operation,a.parent,a.generation),(Operation::Substitute,1,2));
            assert_eq!(v.save_receipts(),1);
            assert_eq!(contents(&mut v,leaf),expected);
            let updated=v.image();
            assert_eq!(&original[1..],&updated[1..]);
            assert_recovery(&updated,leaf,&expected,&old,a);
            saved+=1;continue;
        }
        match outcome {
            "deny"=>assert_eq!(d.choose(&mut v,&idx,page,Key::Escape,20),Ok(Outcome::Kept)),
            "cancel"=>{d.clear();assert_eq!(d.choose(&mut v,&idx,page,Key::CtrlEnter,20),Err(Problem::Stale));},
            "stale"=>{idx.clear();assert_eq!(d.choose(&mut v,&idx,page,Key::CtrlEnter,20),Err(Problem::Stale));},
            "changed"=>{
                let manual=v.approve(Right::Replace,leaf).unwrap();
                v.store(manual,Destination::Replace(quote.revision()),"Manual copy").unwrap();
                let current=v.image();let writes=v.count(0);
                assert_eq!(d.choose(&mut v,&idx,page,Key::CtrlEnter,20),Err(Problem::Stale));
                assert_eq!(current,v.image());assert_eq!(writes,v.count(0));
                assert_eq!(contents(&mut v,leaf),"Manual copy");
                assert_eq!(v.save_receipts(),1);
                kept+=1;continue;
            }
            "revoke"|"replace"=>{
                v.deny(if outcome=="revoke"{read}else{write});
                assert_eq!(d.choose(&mut v,&idx,page,Key::CtrlEnter,20),Err(Problem::Stale));
            }
            _=>panic!("unknown outcome")
        }
        assert_eq!(v.image(),original);assert_eq!((v.count(0),v.save_receipts()),(0,0));
        assert!(!d.pending());kept+=1;
    }
    assert_eq!((saved,kept,excluded),(32,48,20));
    for key in ["deny","cancel","stale","changed","replace","revoke"] {assert_eq!(reasons[key],8);}
    elapsed.sort_unstable();assert_eq!(elapsed.len(),80);
    println!("REVIEW_TASKS total=100 confirmed=32 exact=32 restored=32 denied=48 abstained=20 unintended_writes=0");
    println!("REVIEW_COST measured=80 preview_p50_ns={} preview_p95_ns={}",elapsed[39],elapsed[75]);
}

fn proposal(text:&str,term:&str,replacement:&str)->(Vault,Inspector,Review){
    let mut v=seed(LEAF,text);let mut idx=Inspector::default();
    let (r,w)=access(&mut v,LEAF);
    let e=ask(&mut v,r,&mut idx,term);
    let d=prepared(&mut v,&idx,r,w,&e.citations()[0],replacement);
    (v,idx,d)
}

#[test]
fn both_visible_cards_and_editor_readback(){
    let (mut v,s,mut d)=proposal(OLD,"complete",NEW);
    let p=paint(&mut d,&mut v,&s,Some("change"));
    let a=save(&mut d,&mut v,&s,p);
    let mut v=Vault::mount(USER,&v.image()).unwrap();
    let (r,w)=access(&mut v,LEAF);
    let readback=Editor::open(&mut v,Some(r)).unwrap();
    assert_eq!(readback.text(),format!("Project notes\r\n{NEW}\r\nEntry closed."));
    assert!(!readback.dirty());
    let empty=Inspector::default();
    let mut restore=Review::default();
    restore.restore(&mut v,r,w,3).unwrap();
    let p=paint(&mut restore,&mut v,&empty,Some("undo"));
    assert_eq!(v.review_audit(r,w).unwrap(),Some(a));
    assert_eq!(save(&mut restore,&mut v,&empty,p).operation,Operation::Restore);
    assert_eq!(contents(&mut v,LEAF),OLD);
    println!("REVIEW_FRAMES change=1 restore=1 stride_guard=1 editor=readback");
}

#[test]
fn benefit_scores_and_hostile_control_bytes_grant_nothing(){
    let mut v=seed(LEAF,OLD);let mut s=Inspector::default();
    let (r,w)=access(&mut v,LEAF);let a=ask(&mut v,r,&mut s,"complete");
    let c=&a.citations()[0];
    let original=v.image();
    let mut d=Review::default();
    for i in 0..40 {
        let q=d.invite(&mut v,&s,r,w,c,8).unwrap();
        let mut bad=response(q,Some(1));bad[i]^=0x80;
        // A changed in-range score remains advisory. It can at most open a review.
        let got=d.suggest(&mut v,&s,c,&bad,NEW,9);
        if got.is_ok(){assert!(i>=32);assert!(d.pending());}
        assert_eq!(v.image(),original); d.clear();
    }
    for vote in [None,Some(0)] {
        let q=d.invite(&mut v,&s,r,w,c,10).unwrap();
        assert_eq!(d.suggest(&mut v,&s,c,&response(q,vote),NEW,11),Err(Problem::Abstain));
        assert!(!d.pending());
    }
    for invalid in ["a\nb","x\ry","a\0b","trick\u{202e}","unseen\u{2069}",&"X".repeat(513),c.quote()] {
        let q=d.invite(&mut v,&s,r,w,c,10).unwrap();
        assert!(d.suggest(&mut v,&s,c,&response(q,Some(1)),invalid,11).is_err());
        assert!(!d.pending());
    }
    let q=d.invite(&mut v,&s,r,w,c,10).unwrap();
    let q2=d.invite(&mut v,&s,r,w,c,11).unwrap();assert_ne!(q.request_id(),q2.request_id());
    assert_eq!(d.suggest(&mut v,&s,c,&response(q,Some(1)),NEW,12),Err(Problem::Invalid));
    assert_eq!((v.image(),v.count(0),v.save_receipts()),(original,0,0));
}

#[test]
fn same_revision_wrong_grant_and_wrong_citation_are_rejected(){
    let mut v=seed(LEAF,"alpha\nalpha");let mut s=Inspector::default();
    let (r,w)=access(&mut v,LEAF);
    let read2=v.approve(Right::Read,LEAF).unwrap();
    let other=v.approve(Right::Replace,"outside.txt").unwrap();
    let a=ask(&mut v,r,&mut s,"alpha");let c=&a.citations()[0];
    let mut d=Review::default();
    for (read,write) in [(r,r),(w,r),(r,other),(read2,w)]{
        assert!(d.invite(&mut v,&s,read,write,c,1).is_err());
    }
    let q=d.invite(&mut v,&s,r,w,c,3).unwrap();
    assert_eq!(d.suggest(&mut v,&s,&a.citations()[1],&response(q,Some(1)),NEW,4),Err(Problem::Stale));
    let mut d=prepared(&mut v,&s,r,w,c,NEW);
    let p=paint(&mut d,&mut v,&s,None);
    let mut other_v=Vault::mount(USER,&v.image()).unwrap();
    assert!(d.choose(&mut other_v,&s,p,Key::CtrlEnter,17).is_err());
    assert_eq!(v.image(),other_v.image());
    assert_eq!((v.save_receipts(),other_v.save_receipts()),(0,0));
}

#[test]
fn active_screen_is_required_and_old_tokens_or_expiry_fail(){
    for kind in 0..10 {
        let (mut v,s,mut d)=proposal(OLD,"complete",NEW);
        let observed=v.image();
        let p=paint(&mut d,&mut v,&s,None);
        let mut now=20;let mut key=Key::CtrlEnter;
        match kind {
            0=>{let _=paint(&mut d,&mut v,&s,None);},
            1=>v.expire(),
            2=>v.read_only(),
            3=>d.clear(),
            4=>now=10+MAX_AGE,
            5=>now=14,
            6=>key=Key::Enter,
            7=>key=Key::Next,
            8=>v.space=10,
            _=>{
                let mut data=vec![7u32;(WIDTH-1)*HEIGHT];
                let mut small=Surface::new(&mut data,WIDTH-1,HEIGHT,WIDTH-1,PixelFormat::GOP_BGR).unwrap();
                assert!(matches!(d.draw(&mut v,&s,&mut small,16),Err(Problem::Unseen)));
                assert!(data.iter().all(|&x|x==0));
            }
        }
        let result=d.choose(&mut v,&s,p,key,now);
        if kind==6 {assert_eq!(result,Ok(Outcome::Kept));}
        else {assert!(result.is_err());}
        assert!(!d.pending());
        assert_eq!((v.image(),v.count(0),v.save_receipts()),(observed,0,0));
    }
}

#[test]
fn large_escaped_change_requires_all_pages_and_explicit_confirmation(){
    let old="猫".repeat(165);
    let new="🎨".repeat(128);
    for shortcut in [true,false] {
        let (mut v,s,mut d)=proposal(&old,"猫",&new);
        let mut p=paint(&mut d,&mut v,&s,None);
        let total=p.pages();assert!(total>=4);
        if shortcut {
            assert_eq!(d.choose(&mut v,&s,p,Key::CtrlEnter,15),Err(Problem::Unseen));
            assert_eq!((v.count(0),v.save_receipts()),(0,0));continue;
        }
        for _ in 1..total {
            assert_eq!(d.choose(&mut v,&s,p,Key::Next,15),Ok(Outcome::More));
            p=paint(&mut d,&mut v,&s,None);
            assert_eq!(v.count(0),0);
        }
        save(&mut d,&mut v,&s,p);
        assert_eq!(contents(&mut v,LEAF),new);
    }
}

#[test]
fn restore_requires_its_own_grants_and_confirmation_and_preserves_manual_edit(){
    for action in 0..6 {
        let (mut v,s,mut d)=proposal(OLD,"complete",NEW);
        let frame=paint(&mut d,&mut v,&s,None);
        save(&mut d,&mut v,&s,frame);
        let (r,w)=access(&mut v,LEAF);
        let (doc,_)=v.read(r).unwrap();
        let mut undo=Review::default();
        undo.restore(&mut v,r,w,10).unwrap();
        let p=paint(&mut undo,&mut v,&s,None);
        let mut key=Key::CtrlEnter;
        match action{
            0=>v.deny(w),1=>v.deny(r),2=>key=Key::Escape,
            3=>v.expire(),4=>v.space=4,
            _=>{v.store(w,Destination::Replace(doc.revision),"manual").unwrap();}
        }
        let old=v.image();let writes=v.count(0);
        let answer=undo.choose(&mut v,&s,p,key,18);
        if action==2 {assert_eq!(answer,Ok(Outcome::Kept));} else {assert!(answer.is_err());}
        assert_eq!(v.image(),old);assert_eq!(v.count(0),writes);
        if action==5 {
            let (r,w)=access(&mut v,LEAF);
            assert_eq!(v.review_audit(r,w).unwrap(),None);
            assert_eq!(undo.restore(&mut v,r,w,20),Err(Problem::Unavailable));
        }
    }
}

fn stage(image:&Image,inverse:bool)->(Vault,Inspector,Review,Painted) {
    let mut v=Vault::mount(USER,image).unwrap();
    let mut s=Inspector::default();
    let (r,w)=access(&mut v,LEAF);
    let mut d=if inverse {
        let mut undo=Review::default();undo.restore(&mut v,r,w,7).unwrap();undo
    } else {
        let a=ask(&mut v,r,&mut s,"complete");
        prepared(&mut v,&s,r,w,&a.citations()[0],NEW)
    };
    let page=paint(&mut d,&mut v,&s,None);
    (v,s,d,page)
}

#[test]
fn power_cut_on_either_revision_cannot_split_audit_and_selected_text(){
    let old=OLD.to_string()+&"\nmore detail 🐈".repeat(155);
    let current=old.replacen(OLD.lines().nth(1).unwrap(),NEW,1);
    let empty=seed(LEAF,&old).image();
    let mut image=empty.clone();
    let mut cumulative=[0,0];
    for inverse in [false,true]{
        let (mut v,s,mut d,p)=stage(&image,inverse);
        let receipt=save(&mut d,&mut v,&s,p);
        let cuts=v.count(0);
        assert!(cuts>=18);
        let next=v.image();
        let mut outcomes=[0usize,0];
        let pair=if inverse {(&current,&old)} else {(&old,&current)};
        for at in 0..cuts {
            for loss in [Loss::Before,Loss::After,Loss::Prefix(21),Loss::Prefix(343),Loss::Subset(0x15555)]{
                let (mut v,s,mut d,p)=stage(&image,inverse);
                v.arm(0,at,loss);
                assert_eq!(d.choose(&mut v,&s,p,Key::CtrlEnter,22),Err(Problem::Unknown));
                assert!(!v.live() && !d.pending());
                let snap=v.image();
                assert_eq!(&snap[1..],&empty[1..]);
                let mut recovered=Vault::mount(USER,&snap).unwrap();
                let data=contents(&mut recovered,LEAF);
                let (r,w)=access(&mut recovered,LEAF);
                let record=recovered.review_audit(r,w).unwrap();
                if data==*pair.0 {
                    outcomes[0]+=1;
                    if inverse {
                        let a=record.unwrap();
                        assert_eq!((a.operation,a.parent,a.generation),(Operation::Substitute,1,2));
                        let mut retry=Review::default();
                        retry.restore(&mut recovered,r,w,4).unwrap();
                        let idx=Inspector::default();
                        let frame=paint(&mut retry,&mut recovered,&idx,None);
                        save(&mut retry,&mut recovered,&idx,frame);
                        assert_eq!(contents(&mut recovered,LEAF),old);
                    } else {assert!(record.is_none());}
                }else{
                    assert_eq!(data,*pair.1);outcomes[1]+=1;
                    let a=record.unwrap();
                    assert_eq!((a.operation,a.parent,a.generation),(receipt.operation,receipt.parent,receipt.generation));
                    if !inverse {assert_recovery(&snap,LEAF,&current,&old,a);}
                }
            }
        }
        assert!(outcomes[0]>0 && outcomes[1]>0);
        assert_eq!(outcomes.iter().sum::<usize>(),5*cuts);
        cumulative[usize::from(inverse)]=5*cuts;
        image=next;
        println!("REVIEW_CUT restore={} stages={} prior={} committed={} split=0",inverse,cuts,outcomes[0],outcomes[1]);
    }
    assert!(cumulative[0]+cumulative[1]>=180);
}

#[test]
fn malformed_inverse_or_audit_never_recovers_a_plausible_document(){
    let (mut v,s,mut d)=proposal(OLD,"complete",NEW);
    let p=paint(&mut d,&mut v,&s,None);
    save(&mut d,&mut v,&s,p);
    let image=v.image();
    let mut disk=publication::Disk::from_stable(&image[0]);
    let mut bytes=disk.recover().unwrap().data.unwrap();
    // Rebuild a valid publication header around malformed records. This
    // reaches the higher-level format decoder even when its CRC is sound.
    for i in 0..8 {
        let mut corrupt=bytes.clone();
        match i {
            0=>corrupt[8]=3,
            1=>corrupt[9..17].fill(0),
            2=>corrupt[17..25].fill(0),
            3=>corrupt[25..27].fill(255),
            4=>corrupt[27..29].fill(255),
            5=>corrupt[29..31].fill(255),
            6=>corrupt[31]=0xff,
            _=>corrupt[31]=b'\n',
        }
        let mut media=seed(LEAF,OLD).image();
        let mut base=publication::Disk::from_stable(&media[0]);
        base.recover().unwrap();
        let token=base.token().unwrap();
        base.commit(token,1,&corrupt,Default::default()).unwrap();
        media[0]=base.stable().to_vec();
        assert!(Vault::mount(USER,&media).is_err());
    }
    bytes.clear();
}
