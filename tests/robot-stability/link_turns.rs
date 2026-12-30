include!("answer_turns.rs");
use work_runtime::answers::link::{Classifier,Poll};
use aios_bus::m2::{LlmRequest,LlmResponse};
use std::sync::mpsc::sync_channel;
use std::time::Duration;
use std::thread;

// Same pinned status::reply as the user program. Host I/O opens only
// the test model; the worker gets no directory, grant or document.
mod cpu {
    use super::*;
    use std::cell::RefCell;
    use std::io::Read;
    include!("status_core.rs");
    pub fn reply(req:&LlmRequest, expected:&str, have:bool)->Option<LlmResponse> {
        let bytes=expected.as_bytes();
        assert_eq!(req.prompt_text(),bytes);
        assert!(req.prompt[bytes.len()..].iter().all(|b|*b==0));
        assert_ne!(req.req_id,0);
        assert_eq!(req.trace_id,req.req_id.rotate_left(17));
        assert_eq!(req.seq_id,1);
        assert_eq!(req.max_tokens,1);
        let mode=if cfg!(debug_assertions){"checked"}else{"optimized"};
        let f=std::path::Path::new(env!("CARGO_TARGET_DIR")).join(format!("status-{mode}.gguf"));
        let reader=RefCell::new(None);
        let answer=status::reply(req, |path|{
            assert_eq!(path,b"/data/STATUS.GGUF");
            if !have{return None;}
            *reader.borrow_mut()=Some(std::fs::File::open(f).unwrap());
            Some(1)
        }, |id,buffer|{
            assert_eq!(id,1);
            reader.borrow_mut().as_mut().unwrap().read(buffer).ok()
        }, |id|{
            assert_eq!(id,1);
            reader.borrow_mut().take().is_some()
        });
        assert!(reader.borrow().is_none());
        answer
    }
}

fn linked()->(Run,Classifier){
    let mut r=Run::prepared(NOTE);
    let w=r.desk.bind_reader().unwrap();
    assert!(r.desk.bind_reader().is_none());
    r.allow();
    (r,w)
}

fn post(r:&mut Run,text:&str)->u64{
    r.ask(text);
    let at=r.time;
    assert!(matches!(r.worker(Worker::Take),Outcome::Ignored));
    assert_eq!(r.idle(),State::Question);
    assert!(matches!(r.worker(Worker::Take),Outcome::Ignored));
    assert!(r.desk.bind_reader().is_none());
    at
}

fn silent(w:&mut Classifier,t:u64)->Poll {
    w.poll(||t,|_|panic!("worker ran without a live request"))
}

#[test]
fn cpu_thread_and_reuse(){
    let (mut r,mut w)=linked();
    let disk=r.desk.snapshot();
    let owner=thread::current().id();
    for (text,topic,row,line)in [
        ("show wake status",Topic::Timing,1,"timing: loop on schedule"),
        ("show pixel status",Topic::Vision,2,"vision: camera offline"),
        ("show charge status",Topic::Energy,3,"energy: charge low"),
        ("show packet status",Topic::Network,4,"network: link stable"),
    ] {
        let _=post(&mut r,text);
        let t=r.time;
        assert!(!w.vacant());
        w=thread::spawn(move||{
            assert_ne!(thread::current().id(),owner);
            assert_eq!(w.poll(||t,|req|cpu::reply(req,text,true)),Poll::Published);
            assert_eq!(silent(&mut w,t),Poll::Idle);
            w
        }).join().unwrap();
        assert!(r.desk.citations().is_none());
        r.idle();
        r.verify(Method::LocalTopic(topic),if row==1{2}else{1},row,line);
        assert!(w.vacant());
        r.key(ESC);
        assert_eq!(r.edit(),NOTE);
    }
    assert_eq!(r.desk.snapshot(),disk);
    println!("LINK_CPU prompts=4 replies=4 separate_thread=1 grants=0 writes=0");
}

#[test]
fn held_worker_cannot_block_edit_or_overtake_next(){
    let(mut r,mut w)=linked();
    post(&mut r,"wake");
    let stamp=r.time;
    let (entered,signal)=sync_channel(0);
    let (go,gate)=sync_channel(0);
    let job=thread::spawn(move||{
        let verdict=w.poll(||stamp,|req|{
            entered.send(()).unwrap();
            gate.recv_timeout(Duration::from_secs(20)).unwrap();
            cpu::reply(req,"wake",true)
        });
        assert_eq!(verdict,Poll::Discarded);
        w
    });
    signal.recv_timeout(Duration::from_secs(20)).unwrap();
    let shown=r.desk.frames();
    for _ in 0..64 {assert_eq!(r.idle(),State::Question);}
    assert_eq!(shown,r.desk.frames());
    assert_eq!(r.key(ESC),State::Ready);
    r.type_line("r");
    assert_eq!(r.edit(),format!("{NOTE}r"));
    r.ctrl(44);
    assert_eq!(r.edit(),NOTE);
    assert!(!r.desk.inspect().editor().unwrap().dirty());
    assert_eq!(r.file("report.txt").unwrap(),NOTE.as_bytes());
    post(&mut r,"packet");
    go.send(()).unwrap();
    let mut w=job.join().unwrap();
    r.idle();
    assert!(r.desk.citations().is_none());
    assert_eq!(w.poll(||r.time,|req|cpu::reply(req,"packet",true)),Poll::Published);
    r.idle();
    r.verify(Method::LocalTopic(Topic::Network),1,4,"network: link stable");
    println!("LINK_STALL idle=64 escape=1 edit=1 old=discarded next=network");
}

#[test]
fn preclaim_cancellation_and_shutdown(){
    for i in 0..6{
        let (mut r,mut w)=linked();
        post(&mut r,"wake");
        match i{
            0=>{r.key(ESC);}
            1=>{let down=mon(2,r.time,false);r.worker(Worker::Health(&down));}
            2=>{r.time+=750;r.idle();}
            3=>r.desk.interrupt(),
            4=>{r.desk.retire();},
            _=>drop(r),
        }
        assert!(w.vacant());
        let p=silent(&mut w,500);
        assert!(if i<3{p==Poll::Idle}else{p==Poll::Closed});
    }
    println!("LINK_CANCEL edges=6 invoked=0 cleared=6");
}

#[test]
fn simultaneous_escape_and_health_precede_reply(){
    for lost in [false,true]{
        let (mut r,mut w)=linked();
        post(&mut r,"wake");
        assert_eq!(w.poll(||r.time,|req|cpu::reply(req,"wake",true)),Poll::Published);
        if lost{
            let down=mon(2,r.time,false);
            r.worker(Worker::Health(&down));
        }else{
            assert_eq!(r.key(ESC),State::Ready);
        }
        assert!(w.vacant());
        r.idle();
        assert!(r.desk.citations().is_none());
        assert_eq!(r.edit(),NOTE);
    }
}

#[test]
fn deadline_at_both_ends_and_no_early_answer(){
    for delay in [749,750,751]{
        let(mut r,mut w)=linked();
        let at=post(&mut r,"image");
        let decision=w.poll(||at+delay,|req|{
            assert!(delay<750);
            cpu::reply(req,"image",true)
        });
        assert_eq!(decision,if delay==749{Poll::Published}else{Poll::Expired});
        r.idle();
        assert!(r.desk.citations().is_none()); // future evidence
        r.time=at+delay-2;r.idle();
        assert_eq!(r.desk.citations().is_some(),delay==749);
        assert!(w.vacant());
    }
    for delay in [749,750,751]{
        let(mut r,mut w)=linked();
        let at=post(&mut r,"image");
        assert_eq!(w.poll(||r.time,|req|cpu::reply(req,"image",true)),Poll::Published);
        r.time=at+delay-2;r.idle();
        assert_eq!(r.desk.citations().is_some(),delay==749);
        assert!(w.vacant());
    }
    println!("LINK_LIMIT endpoints=2 accepted=749 deferred=future refused=750,751");
}

#[test]
fn expired_during_work_and_health_cannot_renew_old_job(){
    for reverse in [false,true]{
        let(mut r,mut w)=linked();
        let at=post(&mut r,"wake");
        let mut clock=[r.time,if reverse{r.time-1}else{at+750}].into_iter();
        assert_eq!(w.poll(||clock.next().unwrap(),|req|cpu::reply(req,"wake",true)),Poll::Expired);
        assert_eq!(silent(&mut w,r.time),Poll::Idle);
        r.time=at+750;r.idle();
        assert!(r.desk.citations().is_none() && w.vacant());
    }
    let(mut r,mut w)=linked();
    r.time+=740;
    post(&mut r,"packet");
    let seq=mon(2,r.time,true);
    r.worker(Worker::Health(&seq));
    r.time+=400;
    assert_eq!(silent(&mut w,r.time),Poll::Expired);
    r.idle();
    assert!(r.desk.citations().is_none() && w.vacant());
    assert!(r.desk.inspect().local());
}

#[test]
fn worker_drops_and_disconnect_during_copy(){
    let(mut r,mut w)=linked();
    post(&mut r,"packet");
    let time=r.time;
    // Force cancellation after the worker snapshot, before final claim.
    assert_eq!(w.poll(||{r.key(ESC);time},|_|panic!("leaked snapshot")),Poll::Discarded);
    assert!(w.vacant());
    post(&mut r,"wake");
    drop(w);
    let before=r.last.clone();
    r.idle();
    assert_ne!(before,r.last);
    assert!(r.desk.citations().is_none());
    r.key(ESC);
    assert!(r.desk.bind_reader().is_none());
    let down=mon(2,r.time,false);
    r.worker(Worker::Health(&down));
    assert!(!r.desk.inspect().local());
    let mut other=r.desk.bind_reader().unwrap();
    assert_eq!(silent(&mut other,r.time),Poll::Idle);
    r.type_line("n");
    assert_eq!(r.edit(),format!("{NOTE}n"));
}

#[test]
fn canonical_fallback_only(){
    for mode in 0..5{
        let(mut r,mut w)=linked();
        let backup=r.desk.snapshot();
        post(&mut r,"camera");
        let sent=w.poll(||r.time,|req|{
            let mut reply=cpu::reply(req,"camera",false)?;
            match mode{
                1=>reply.trace_id^=1,
                2=>reply.text[159]=1,
                3=>reply.tokens_generated=1,
                4=>return None,
                _=>{}
            }
            Some(reply)
        });
        assert_eq!(sent,if mode==0{Poll::Published}else{Poll::Malformed});
        r.idle();
        if mode==0 {r.verify(Method::NoModelLiteral,1,2,"vision: camera offline");}
        else {assert!(r.desk.citations().is_none());}
        assert_eq!(r.desk.snapshot(),backup);
        assert!(w.vacant());
    }
}

#[test]
fn no_scope_without_visible_consent(){
    let mut r=Run::prepared(NOTE);
    let mut w=r.desk.bind_reader().unwrap();
    r.ask("camera");
    r.idle();
    assert!(w.vacant());
    assert_eq!(silent(&mut w,r.time),Poll::Idle);
    r.key(ESC);
    r.allow();
    r.ctrl(23);
    r.type_line("packet");
    r.ctrl(ENTER); // no quiet boundary after the edit
    assert_eq!(r.idle(),State::Question);
    assert!(w.vacant());
    assert_eq!(silent(&mut w,r.time),Poll::Idle);
    r.key(ESC);
    assert_eq!(r.edit(),NOTE);
}

#[test]
fn failed_transfer_and_frozen_worker_do_not_authorize_late_reads(){
    let(mut r,mut w)=linked();
    post(&mut r,"packet");
    let t=r.time;
    assert_eq!(r.send(&scans(&pair(36)),W*H-1),Err(Stop::Transfer));
    assert!(w.vacant());
    assert_eq!(silent(&mut w,t),Poll::Closed);
    let (mut r,mut w)=linked();
    let at=post(&mut r,"wake");
    let snap=r.desk.snapshot();
    while r.time<at+750{assert_eq!(r.idle(),State::Question);}
    assert!(w.vacant());
    assert_eq!(silent(&mut w,r.time),Poll::Idle);
    assert!(r.desk.citations().is_none());
    r.key(ESC);r.type_line("x");
    assert_eq!(r.edit(),format!("{NOTE}x"));
    assert_ne!(r.desk.snapshot(),snap); // only the editor writes a new draft
}

#[test]
fn a_second_worker_can_never_return_the_first_workers_evidence(){
    let (mut r,mut w)=linked();
    let (mut other,mut second)=linked();
    post(&mut r,"wake");
    post(&mut other,"wake");
    let mut saved=None;
    assert_eq!(w.poll(||r.time,|req|{
        saved=cpu::reply(req,"wake",true);
        saved
    }),Poll::Published);
    assert_eq!(second.poll(||other.time,|_|saved),Poll::Malformed);
    other.idle();
    r.idle();
    assert!(other.desk.citations().is_none());
    r.verify(Method::LocalTopic(Topic::Timing),2,1,"timing: loop on schedule");
    assert!(w.vacant() && second.vacant());
}
