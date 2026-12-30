include!("runtime_turns.rs");
use work_runtime::answers::{Event as Worker,Outcome,Question,Response};
use project_reader::{Method,Topic};

mod adapter {
    use std::cell::Cell;
    use aios_bus::m2::{LlmRequest,LlmResponse,NO_STOP_TOKEN,RESP_STATUS_DONE};
    use aios_gguf::fixture::{status as export,STATUS_BYTES};
    use project_reader::Topic;
    include!("status_core.rs");
    include!("status_fixture.rs");
    pub fn evaluate(prompt:&str,present:bool)->Option<Topic>{
        let mode=if cfg!(debug_assertions){"checked"}else{"optimized"};
        let file=std::fs::read(std::path::Path::new(env!("CARGO_TARGET_DIR"))
            .join(format!("status-{mode}.gguf"))).unwrap();
        assert_eq!(file,trained());
        let r=receive(&request(prompt.as_bytes()),present.then_some(file.as_slice()),17,true);
        if r.status!=RESP_STATUS_DONE{
            assert_eq!(r.tokens_generated,0);
            return None;
        }
        assert_eq!(r.tokens_generated,1);
        match r.text(){
            b"timing"=>Some(Topic::Timing),b"vision"=>Some(Topic::Vision),
            b"energy"=>Some(Topic::Energy),b"network"=>Some(Topic::Network),
            _=>panic!("unsupported label"),
        }
    }
}

fn mon(seq:u64,t:u64,up:bool)->Vec<u8>{
    let mut v=Vec::from(&b"MON1"[..]);
    v.extend(seq.to_le_bytes());v.extend(t.to_le_bytes());
    for u in [4u32,213,17,512,7,8,if up{6}else{2}]{v.extend(u.to_le_bytes());}
    v
}
fn evaluated(q:Question,expected:&str,file:bool)->Response{
    assert_eq!(q.prompt(),expected);
    let value=adapter::evaluate(q.prompt(),file);
    q.answer(value)
}
fn keys(t:&str)->Vec<u8>{
    let mut v=vec![];
    for b in t.bytes(){
        let code=match b {
            b'a'..=b'z'=>[30,48,46,32,18,33,34,35,23,36,37,38,50,49,24,25,16,19,31,20,22,47,17,45,21,44][(b-b'a')as usize],
            b' '=>57,b'\n'=>ENTER,b':'=>39,b'?'=>53,b'.'=>52,_=>panic!("unsupported fixture"),
        };
        if matches!(b,b':'|b'?'){v.extend(chord(42,code));}else{v.extend(pair(code));}
    }
    v
}
const NOTE:&str="timing: loop on schedule\nvision: camera offline\nenergy: charge low\nnetwork: link stable\ntiming: one long wake\nzzz";
impl Run {
    fn type_line(&mut self,t:&str){
        for bytes in t.as_bytes().chunks(6){
            self.raw(&keys(std::str::from_utf8(bytes).unwrap()));
        }
    }
    fn prepared(text:&str)->Self{
        let mut r=Self::new();
        r.alt(2);
        r.type_line(text);
        assert_eq!(r.edit(),text);
        assert_eq!(r.ctrl(31),State::Question);
        r.type_line("report");
        assert_eq!(r.confirm(),State::Ready);
        assert_eq!(r.file("report.txt").unwrap(),text.as_bytes());
        r
    }
    fn worker(&mut self,event:Worker<'_>)->Outcome{
        self.desk.reader_event(self.time,event,|frame|{
            self.last=frame.to_vec();frame.len()
        }).unwrap()
    }
    fn allow(&mut self){
        self.alt(5);
        let health=mon(1,self.time,true);
        assert!(matches!(self.worker(Worker::Health(&health)),Outcome::Health(true)));
        assert!(!self.desk.inspect().local());
        assert_eq!(self.key(ENTER),State::Question);
        assert_eq!(self.confirm(),State::Ready);
        assert!(self.desk.inspect().local());
        self.alt(2);
        assert_eq!(self.desk.focus(),Some(App::Notes));
    }
    fn ask(&mut self,q:&str){
        assert_eq!(self.ctrl(23),State::Question);
        self.type_line(q);
        assert_eq!(self.confirm(),State::Question);
    }
    fn take(&mut self)->Question{
        let Outcome::Issued(q)=self.worker(Worker::Take) else {panic!("no question")};
        assert!(matches!(self.worker(Worker::Take),Outcome::Ignored));
        q
    }
    fn finish_job(&mut self,answer:Response){
        assert!(matches!(self.worker(Worker::Return(answer)),Outcome::Accepted));
    }
    fn verify(&self,how:Method,n:usize,at:usize,body:&str){
        let (e,i)=self.desk.citations().unwrap();
        assert_eq!(e.method(),how);
        assert_eq!(e.location(),(17,"Projects","report.txt"));
        assert_eq!(e.citations().len(),n);
        let line=&e.citations()[i];
        assert_eq!((line.line(),line.quote()),(at,body));
        assert_eq!(&self.edit()[line.bytes()],body);
        assert_eq!(line.revision(),self.desk.inspect().editor().unwrap().file().unwrap().revision);
    }
}

#[test]
fn topic_from_real_worker_and_source_bytes(){
    let mut r=Run::prepared(NOTE);
    let disk=r.desk.snapshot();
    r.allow();
    r.save("note-ready");
    r.ctrl(23);r.type_line("show wake status");
    r.save("note-scope");
    assert!(matches!(r.worker(Worker::Take),Outcome::Ignored));
    assert_eq!(r.ctrl(ENTER),State::Question);
    assert!(matches!(r.worker(Worker::Take),Outcome::Ignored));
    assert_eq!(r.confirm(),State::Question);
    r.save("note-wait");
    let q=r.take();
    for _ in 0..64{assert_eq!(r.idle(),State::Question);}
    r.finish_job(evaluated(q,"show wake status",true));
    let k=Method::LocalTopic(Topic::Timing);
    r.verify(k,2,1,"timing: loop on schedule");
    r.save("note-time");
    r.key(36);r.key(36);
    r.verify(k,2,5,"timing: one long wake");
    r.save("note-next");
    r.key(37);r.key(37);
    r.verify(k,2,1,"timing: loop on schedule");
    r.key(ESC);
    assert!(r.desk.citations().is_none());
    for (prompt,topic,row,line) in [
        ("show pixel status",Topic::Vision,2,"vision: camera offline"),
        ("show charge status",Topic::Energy,3,"energy: charge low"),
        ("show packet status",Topic::Network,4,"network: link stable"),
    ]{
        r.ask(prompt);
        let q=r.take();
        r.finish_job(evaluated(q,prompt,true));
        r.verify(Method::LocalTopic(topic),1,row,line);
        r.key(ESC);
    }
    assert_eq!(r.edit(),NOTE);
    assert_eq!(r.desk.snapshot(),disk);
    println!("NOTE_TOPICS model=4 citations=5 idle=64 writes=0");
}

#[test]
fn default_off_and_manual_scope(){
    let mut r=Run::prepared(NOTE);
    let saved=r.desk.snapshot();
    r.ask("camera");
    assert!(matches!(r.worker(Worker::Take),Outcome::Ignored));
    r.verify(Method::Literal,1,2,"vision: camera offline");
    r.save("note-manual");
    r.key(ESC);
    r.allow();
    r.ask("summarize the selection");
    assert!(matches!(r.worker(Worker::Take),Outcome::Ignored));
    r.verify(Method::OpeningLines,3,1,"timing: loop on schedule");
    r.key(ESC);
    r.ask("which tests got slower?");
    let (e,_)=r.desk.citations().unwrap();
    assert_eq!(e.method(),Method::DurationIncrease);
    assert!(e.abstained());
    assert!(matches!(r.worker(Worker::Take),Outcome::Ignored));
    assert_eq!(r.desk.snapshot(),saved);
}

#[test]
fn fallback_is_labeled_and_never_fabricates_a_quote(){
    let mut r=Run::prepared(NOTE);
    r.allow();
    for (text,file,found) in [("zzz",true,true),("camera",false,true),("miss",false,false)]{
        r.ask(text);
        let q=r.take();
        r.finish_job(evaluated(q,text,file));
        let (e,_)=r.desk.citations().unwrap();
        assert_eq!(e.method(),Method::NoModelLiteral);
        assert_eq!(!e.abstained(),found);
        if text=="camera"{r.save("note-fallback");}
        r.key(ESC);
    }
}

#[test]
fn late_results_cannot_reopen_or_replace_a_request(){
    let mut a=Run::prepared(NOTE);
    let mut b=Run::prepared("network: second session");
    a.allow();b.allow();
    a.ask("wake");
    let old=a.take();
    a.key(ESC);
    a.ask("packet");
    b.ask("packet");
    let current=a.take();
    let other=b.take();
    assert!(matches!(a.worker(Worker::Return(evaluated(old,"wake",true))),Outcome::Ignored));
    assert!(matches!(b.worker(Worker::Return(evaluated(current,"packet",true))),Outcome::Ignored));
    assert!(a.desk.citations().is_none() && b.desk.citations().is_none());
    b.finish_job(evaluated(other,"packet",true));
    b.verify(Method::LocalTopic(Topic::Network),1,1,"network: second session");
    assert!(a.desk.citations().is_none());
    assert_eq!(a.key(ESC),State::Ready);
    assert_eq!(a.edit(),NOTE);
}

#[test]
fn wait_deadline_and_idle_expiry_scrub_results(){
    for delay in [749,750,751] {
        let mut r=Run::prepared(NOTE);
        r.allow();
        r.ask("image");
        let q=r.take();
        r.time+=delay;
        let done=r.worker(Worker::Return(evaluated(q,"image",true)));
        assert_eq!(matches!(done,Outcome::Accepted),delay<750);
        assert_eq!(r.desk.citations().is_some(),delay<750);
        if delay==749{
            let before=r.last.clone();
            r.time+=300;
            assert_eq!(r.idle(),State::Question);
            assert!(!r.desk.inspect().local());
            assert!(r.desk.citations().is_none());
            assert!(r.last!=before);
            r.save("note-expired");
        }
        assert!(matches!(r.worker(Worker::Take),Outcome::Ignored));
        assert_eq!(r.key(ESC),State::Ready);
    }
    println!("NOTE_DEADLINE accepted=749 refused=750,751 stale_result=cleared");
}

#[test]
fn repeated_health_lost_worker_and_short_report_cancel(){
    for i in 0..3{
        let mut r=Run::prepared(NOTE);
        r.allow();
        r.ask("charge");
        let q=r.take();
        let mut raw=mon(if i==0{1}else{2},r.time,i!=1);
        if i==2{raw.pop();}
        let outcome=r.worker(Worker::Health(&raw));
        assert_eq!(matches!(outcome,Outcome::Health(true)),i==1);
        assert!(!r.desk.inspect().local());
        assert!(matches!(r.worker(Worker::Return(evaluated(q,"charge",true))),Outcome::Ignored));
        assert!(r.desk.citations().is_none());
        r.key(ESC);
        r.ask("charge");
        r.verify(Method::Literal,1,3,"energy: charge low");
    }
}

#[test]
fn stale_setting_confirmation_does_not_become_note_input(){
    let mut r=Run::prepared(NOTE);
    r.alt(5);
    let m=mon(1,r.time,true);
    r.worker(Worker::Health(&m));
    assert_eq!(r.key(ENTER),State::Question);
    r.idle();
    r.time+=1001;
    assert_eq!(r.ctrl(ENTER),State::Ready);
    assert!(!r.desk.inspect().local());
    assert!(matches!(r.worker(Worker::Take),Outcome::Ignored));
    r.alt(2);
    assert_eq!(r.edit(),NOTE);
}

#[test]
fn cannot_confirm_unseen_edited_or_empty_queries(){
    let mut r=Run::prepared(NOTE);r.allow();
    let mut seq=Vec::from(chord(CTRL,23));
    seq.extend(keys("wake"));
    seq.extend(chord(CTRL,ENTER));
    r.raw(&seq);
    r.confirm();
    assert!(matches!(r.worker(Worker::Take),Outcome::Ignored));
    r.type_line("charge");
    r.idle();
    let mut bundle=keys("x");
    bundle.extend(chord(CTRL,ENTER));
    r.raw(&bundle);
    assert!(matches!(r.worker(Worker::Take),Outcome::Ignored));
    r.key(14);
    r.confirm();
    assert_eq!(r.take().prompt(),"charge");
    r.key(ESC);
    r.ctrl(23);r.type_line(&"a".repeat(57));r.confirm();
    assert!(matches!(r.worker(Worker::Take),Outcome::Ignored));
    r.key(14);r.confirm();
    assert_eq!(r.take().prompt(),"a".repeat(56));
}

#[test]
fn no_read_of_a_draft_or_an_unsaved_revision(){
    let mut r=Run::new();r.alt(2);
    r.type_line("private draft");
    assert_eq!(r.ctrl(23),State::Ready);
    assert!(matches!(r.worker(Worker::Take),Outcome::Ignored));
    let mut r=Run::prepared(NOTE);
    r.allow();r.type_line("x");
    let disk=r.desk.snapshot();
    assert_eq!(r.ctrl(23),State::Ready);
    assert!(r.desk.citations().is_none());
    assert!(matches!(r.worker(Worker::Take),Outcome::Ignored));
    assert_eq!(r.desk.snapshot(),disk);
    assert_eq!(r.file("report.txt").unwrap(),NOTE.as_bytes());
}

#[test]
fn short_frame_or_interrupted_session_retires_a_pending_question(){
    let mut r=Run::prepared(NOTE);
    r.allow();r.ask("miss");
    let q=r.take();
    let response=evaluated(q,"miss",true);
    assert!(matches!(r.desk.reader_event(r.time,Worker::Return(response),|f|f.len()-1),Err(Stop::Transfer)));
    assert!(r.desk.citations().is_none());
    assert!(matches!(r.desk.reader_event(r.time,Worker::Take,|_|0),Err(Stop::Transfer)));
    let mut r=Run::prepared(NOTE);
    r.allow();r.ask("miss");
    let q=r.take();
    r.desk.interrupt();
    assert!(matches!(r.desk.reader_event(r.time,Worker::Return(evaluated(q,"miss",true)),|_|0),Err(Stop::Input)));
}

#[test]
fn held_pointer_and_unavailable_services_do_not_grant_access(){
    let mut r=Run::prepared(NOTE);
    r.pass(&[mv(460,330),btn(true)]);
    assert_eq!(r.ctrl(23),State::Ready);
    r.pass(&[btn(false)]);
    assert!(r.desk.citations().is_none());
    r.ask("missing");
    assert!(r.desk.citations().unwrap().0.abstained());
    r.alt(4);r.alt(1);r.ctrl(31);r.key(ENTER);
    assert_eq!(r.desk.focus(),Some(App::Notes));
    assert_eq!(r.edit(),NOTE);
    assert_eq!(r.key(ESC),State::Ready);
    println!("NOTE_AUTH draft=refused modal=isolated held=refused automatic_grants=0");
}

#[test]
fn revoked_reply_cannot_leak_into_a_fresh_owner(){
    let mut r=Run::prepared(NOTE);
    r.allow();r.ask("packet");
    let old=r.take();
    let mut s=Run::prepared(NOTE);
    s.allow();s.ask("packet");
    let q=s.take();
    assert!(matches!(s.worker(Worker::Return(evaluated(old,"packet",true))),Outcome::Ignored));
    assert!(s.desk.citations().is_none());
    s.finish_job(evaluated(q,"packet",true));
    s.verify(Method::LocalTopic(Topic::Network),1,4,"network: link stable");
    let before=s.last.clone();
    let bad=mon(2,s.time,false);
    s.worker(Worker::Health(&bad));
    assert!(s.desk.citations().is_none() && before!=s.last);
}
