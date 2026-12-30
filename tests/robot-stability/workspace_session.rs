//! Same-program host rehearsal. Genuine scan set 1 decoding, local surfaces,
//! selected-object service, optional CPU topic model, simulated media.
//! No time or physical reliability is inferred from the logical clock.
use aios_bus::m2::{LlmRequest,LlmResponse,NO_STOP_TOKEN,RESP_STATUS_DONE};
use aios_gguf::fixture::{status as export, STATUS_BYTES};
use aios_text_render::{Surface,PixelFormat};
use aios_vfs::selected::{Grant,Right};
use change_preview::{Problem,Operation,Question,WIDTH,HEIGHT};
use decisions::Advice;
use desktop_apps::{notes_client::{Home,Issue},wm::HEAP_PIXELS,clients::MAX_BYTES};
use project_reader::{Assist,Inspector,Topic,Method,Citation,Evidence};
use std::{cell::Cell,io::Write};
use vault::{Vault,Image,DRAFT,review::{Review,Key,Outcome}};
use work_shell::{Desk,App,Effect,Input,W,H,Health,Verdict};
use work_review::Pending;
use work_input::Driver;
use publication::Loss;
include!("status_core.rs");
include!("status_fixture.rs");
include!("project_topic.rs");

const ID:u64=107;
const NAME:&str="notes.txt";
const BODY:&str="Project notes\r\ntiming: use fresh inputs.\r\nKeep manual control.\r\n";
const MANUAL:&str="xProject notes\r\ntiming: use fresh inputs.\r\nKeep manual control.\r\n";
const LINE:&str="timing: use the newest complete frame.";
const AFTER:&str="xProject notes\r\ntiming: use the newest complete frame.\r\nKeep manual control.\r\n";
const OTHER:&str="Hidden telemetry phrase: never export.";
const LALT:u8=0x38;
const LCTRL:u8=0x1d;
const ENTER:u8=0x1c;
const CLOSE:u8=0x11;
fn keep(name:&str,b:&[u8]){
    let mode=if cfg!(debug_assertions){"checked"}else{"optimized"};
    let path=std::path::Path::new(env!("CARGO_TARGET_DIR")).join(format!("rehearse-{name}-{mode}"));
    let mut f=std::fs::File::options().write(true).create_new(true).open(path).unwrap();
    f.write_all(b).unwrap();f.sync_all().unwrap();
}
fn picture(name:&str,f:&[u32]){keep(name,&f.iter().flat_map(|w|w.to_le_bytes()).collect::<Vec<_>>());}
fn volume()->Vault{Vault::seed(ID,&[(NAME,BODY.as_bytes()),("other.txt",OTHER.as_bytes())]).unwrap()}
fn sample(seq:u64,flags:u32)->[u8;48]{
    let mut raw=[0;48];raw[..4].copy_from_slice(b"MON1");
    raw[4..12].copy_from_slice(&seq.to_le_bytes());
    raw[12..20].copy_from_slice(&10u64.to_le_bytes());
    for (i,n) in [4,360,541,2048,9152,16384,flags].into_iter().enumerate(){
        raw[20+i*4..24+i*4].copy_from_slice(&n.to_le_bytes());
    }
    raw
}
struct Lab {v:Vault,d:Desk,k:Driver,seen:u64,ignored:u64,now:u64,history:String}
impl Lab {
    fn attach(mut v:Vault)->Self{
        let listing=v.approve(Right::List,"").unwrap();
        let mut d=Desk::new(&v,listing,&HEAP_PIXELS,MAX_BYTES).unwrap();
        assert!(d.refresh(10,&sample(1,6)));
        Self{v,d,k:Driver::new(),seen:0,ignored:0,now:10,history:String::new()}
    }
    fn display(&mut self)->Vec<u32>{
        let mut image=Vec::new();
        self.d.present(&mut self.v,self.now,|f|{image.extend_from_slice(f);f.len()}).unwrap();
        assert_eq!(image.len(),W*H);
        self.d.verify_focus().unwrap();image
    }
    fn drain(&mut self)->Option<Effect>{
        let mut last=None;
        while let Some(e)=self.k.next(){
            self.seen+=1;
            assert_eq!(e.sequence,self.seen);
            let before=self.d.counts();
            let f=self.d.focus();
            let path=match e.input {
                None=>{self.ignored+=1;"state"}
                Some(ev)=>{
                    last=Some(self.d.input(&mut self.v,self.now,ev).unwrap());
                    if matches!(ev,Input::Press(..)){"key"}else{"ptr"}
                }
            };
            let after=self.d.counts();
            let events:u64=after.delivered.iter().sum::<u64>()-before.delivered.iter().sum::<u64>();
            let shell=after.shell-before.shell;
            assert_eq!(events+shell,u64::from(e.input.is_some()));
            assert_eq!(after.refused,0);
            self.d.verify_focus().unwrap();
            self.history.push_str(&format!("{} {} {:?} {:?} {} {}\n",self.seen,path,f,self.d.focus(),events,shell));
        }
        last
    }
    fn press(&mut self,m:u8,k:u8)->Effect{
        if m!=0 {self.k.keyboard(m);}
        self.k.keyboard(k);self.k.keyboard(k|0x80);
        if m!=0 {self.k.keyboard(m|0x80);}
        assert!(!self.k.blocked());self.drain().unwrap()
    }
    fn packet(&mut self,x:i32,y:i32,b:bool){
        let dy=-y;
        assert!((-255..=255).contains(&x)&&(-255..=255).contains(&dy));
        for c in [8|u8::from(b)|u8::from(x<0)*16|u8::from(dy<0)*32,x as u8,dy as u8]{self.k.mouse(c);}
        assert!(!self.k.blocked());self.drain();
    }
    fn pointer(&mut self,x:i32,y:i32,held:bool){
        while self.k.position()!=(x,y){
            let (a,b)=self.k.position();
            self.packet((x-a).clamp(-115,115),(y-b).clamp(-115,115),held);
        }
    }
    fn enable(&mut self){
        assert_eq!(self.press(LALT,6),Effect::Open(App::Settings));
        assert_eq!(self.press(0,ENTER),Effect::Policy(Verdict::Asked));
        self.display();
        assert_eq!(self.press(LCTRL,ENTER),Effect::Policy(Verdict::Enabled));
        assert_eq!(self.press(LCTRL,CLOSE),Effect::Closed(App::Settings));
        assert!(self.d.local());
    }
    fn start(&mut self,export:bool)->Grant{
        let blank=self.display();
        assert_eq!(self.press(LALT,2),Effect::Open(App::Files));
        let front=self.display();
        assert!(front.iter().zip(&blank).filter(|(x,y)|x!=y).count()>1000);
        self.press(0,ENTER);
        assert_eq!(self.d.files().unwrap().selected().unwrap().name,NAME);
        let Effect::Access(p)=self.press(0,ENTER)else{panic!("missing selected file");};
        // The service reply has its own position. It is never a synthetic
        // keyboard or pointer edge in the device delivery counters.
        let before=self.d.focus();let count=self.d.counts();
        assert_eq!((self.seen,before),(8,Some(App::Files)));
        let r=self.v.selected(p.clone()).unwrap();
        assert_eq!(self.d.open_choice(&mut self.v,&p,r),Ok(Effect::Open(App::Notes)));
        assert_eq!(self.d.counts(),count);
        self.d.verify_focus().unwrap();
        let after=self.d.focus();assert_eq!(after,Some(App::Notes));
        self.history.push_str(&format!("S{} choice {:?} {:?} 0 0\n",self.seen,before,after));
        let doc=self.display();
        if export {picture("entry",&doc);}
        r
    }
    fn range(&mut self){
        let contents=self.d.editor().unwrap().text().to_owned();
        assert_eq!(self.press(LALT,4),Effect::Open(App::Canvas));
        self.display();
        assert_eq!(self.press(LALT,3),Effect::Focus(App::Notes));
        self.display();
        self.pointer(1000,244,false);self.packet(0,0,true);
        assert_eq!(self.d.focus(),Some(App::Canvas));
        self.pointer(565,328,true);self.pointer(355,328,true);self.packet(0,0,false);
        assert!(self.d.marks().iter().map(|w|w.count_ones()).sum::<u32>()>=50);
        let canvas=self.display();
        picture("canvas",&canvas);
        assert_eq!(self.press(LALT,0x32),Effect::Hidden(App::Canvas));
        self.display();
        assert_eq!(self.press(LALT,4),Effect::Focus(App::Canvas));
        assert_eq!(canvas,self.display());
        self.pointer(281,301,false);self.packet(0,0,true);self.packet(0,0,false);
        assert_eq!(self.d.focus(),Some(App::Notes));assert_eq!(self.d.editor().unwrap().text(),contents);
    }
    fn account(&self){
        let a=self.k.audit();let c=self.d.counts();
        assert_eq!(a.issued,a.desktop);assert_eq!(a.issued,self.seen);
        assert!(!a.exhausted);assert_eq!(a.direct+a.shell+a.lost+a.state_lost+a.retired,0);
        assert_eq!(a.issued,c.submitted+self.ignored);
        assert_eq!(c.submitted,c.shell+c.delivered.iter().sum::<u64>());assert_eq!(c.refused,0);
    }
    fn save(&mut self)->Result<(),work_shell::Fault>{
        assert!(matches!(self.press(LCTRL,0x1f),Effect::Destination(_)));
        let w=self.v.approve(Right::Replace,NAME).unwrap();
        self.d.finish(&mut self.v,Some(w))
    }
    fn stop(&mut self){
        while self.d.focus().is_some(){assert!(matches!(self.press(LCTRL,CLOSE),Effect::Closed(_)));}
        assert_eq!(self.d.resources().unwrap(),(0,0));
        self.account();
    }
}

fn answer(question:Question)->[u8;40] {
    let a=Advice{request_id:question.request_id(),deadline_ms:question.deadline(),option_count:2,
        selected:Some(1),score_millionths:990_000,margin_millionths:980_000};
    assert!(!a.grants_execution());a.encode().unwrap()
}
fn cite(t:&mut Lab,s:&mut Inspector,r:Grant)->Evidence{
    let p=t.d.issue(&t.v,t.now).unwrap();
    let mut view=t.v.inspect().unwrap();
    let id=s.add(&mut view,r,||false).unwrap();
    let docs=s.ask(&mut view,id,"Summarize the selection",Assist::Off,||false).unwrap();
    assert_eq!(docs.location(),(17,"Projects",NAME));assert_eq!(docs.method(),Method::OpeningLines);
    assert_eq!(docs.citations().len(),3);assert!(!docs.more());
    for (i,q)in docs.citations().iter().enumerate(){
        assert_eq!(q.line(),i+1);assert!(!q.quote().contains("Hidden telemetry"));
        assert_eq!(s.jump(&mut view,q,||false).unwrap(),q.quote());
    }
    let timed=s.ask(&mut view,id,"Show miss status",Assist::Local(topic),||false).unwrap();
    assert_eq!(timed.method(),Method::LocalTopic(Topic::Timing));
    assert_eq!(timed.citations(),&docs.citations()[1..2]);
    assert!(t.d.valid(&t.v,t.now,&p));
    let quote=&timed.citations()[0];
    assert_eq!(quote.quote(),"timing: use fresh inputs.");
    timed
}
fn prepare(t:&mut Lab,s:&Inspector,r:Grant,c:&Citation)->Pending{
    let w=t.v.approve(Right::Replace,NAME).unwrap();
    let (mut p,q)=Pending::start(&mut t.d,&mut t.v,s,r,w,c,t.now).unwrap();
    p.offer(&mut t.d,&mut t.v,s,c,&answer(q),LINE,t.now).unwrap();
    let mut f=vec![0;WIDTH*HEIGHT];
    assert_eq!(p.show(&mut t.d,&mut t.v,s,t.now,&mut f,|buf|buf.len()),Ok(true));
    assert_ne!(f[0],f[WIDTH*(HEIGHT/2)+WIDTH/2]);
    p
}
fn restore(v:&mut Vault){
    // Local recovery is available even without an inference worker.
    let read=v.approve(Right::Read,NAME).unwrap();
    let write=v.approve(Right::Replace,NAME).unwrap();
    let a=v.review_audit(read,write).unwrap().unwrap();
    assert_eq!((a.operation,a.parent,a.generation),(Operation::Substitute,2,3));
    let mut d=Review::default();let s=Inspector::default();
    d.restore(v,read,write,35).unwrap();
    let mut raw=vec![0;WIDTH*HEIGHT];
    let mut canvas=Surface::new(&mut raw,WIDTH,HEIGHT,WIDTH,PixelFormat::GOP_BGR).unwrap();
    let ticket=d.draw(v,&s,&mut canvas,36).unwrap();
    assert!(ticket.last());
    let Outcome::Saved(a)=d.choose(v,&s,ticket,Key::CtrlEnter,37).unwrap()else{panic!()};
    assert_eq!((a.operation,a.parent,a.generation),(Operation::Restore,3,4));
}
fn stable(parent:&Image,current:&Image){
    assert_eq!(parent.len(),9);assert_eq!(parent[1..DRAFT],current[1..DRAFT]);
}
#[test]
fn keyboard_pointer_worker_manual_edit_commit_and_undo_traverse_the_same_document(){
    let mut t=Lab::attach(volume());let seed=t.v.image();
    keep("before",&seed[0]);
    let r=t.start(true);assert_eq!(t.d.editor().unwrap().text(),BODY);
    t.range();
    t.enable();
    assert_eq!(t.d.focus(),Some(App::Notes));
    let mut s=Inspector::default();
    let quoted=cite(&mut t,&mut s,r);let c=&quoted.citations()[0];
    let mut declined=prepare(&mut t,&s,r,c);
    assert_eq!(declined.press(&mut t.d,&mut t.v,&s,Key::Escape,11),Ok(Outcome::Kept));
    assert_eq!(seed,t.v.image());t.now=11;
    let mut stale=prepare(&mut t,&s,r,c);
    let mut stale_after_save=prepare(&mut t,&s,r,c);
    t.now=12;
    assert_eq!(t.press(0,0x2d),Effect::Received(App::Notes));
    assert_eq!(t.d.editor().unwrap().text(),MANUAL);
    let draft=t.v.image();assert_eq!(draft[0],seed[0]);assert_ne!(draft[DRAFT],seed[DRAFT]);
    assert_eq!(stale.press(&mut t.d,&mut t.v,&s,Key::CtrlEnter,13),Err(Problem::Stale));
    assert_eq!(draft,t.v.image());t.now=14;
    t.save().unwrap();
    let manual=t.v.image();
    assert_eq!(stale_after_save.press(&mut t.d,&mut t.v,&s,Key::CtrlEnter,15),Err(Problem::Stale));
    assert_eq!(t.v.image(),manual);assert_ne!(manual[0],seed[0]);stable(&seed,&manual);
    assert!(s.jump(&mut t.v.inspect().unwrap(),c,||false).is_err());
    assert!(t.v.read(r).is_err());keep("manual",&manual[0]);
    t.now=16;
    assert_eq!(t.press(LCTRL,CLOSE),Effect::Closed(App::Notes));
    s.clear();assert_eq!(s.retained_bytes(),0);
    let grant=t.v.approve(Right::Read,NAME).unwrap();
    let new_cite=cite(&mut t,&mut s,grant);
    let mut final_offer=prepare(&mut t,&s,grant,&new_cite.citations()[0]);
    let Outcome::Saved(a)=final_offer.press(&mut t.d,&mut t.v,&s,Key::CtrlEnter,17).unwrap()else{panic!()};
    assert_eq!((a.operation,a.parent,a.generation),(Operation::Substitute,2,3));
    assert_eq!(final_offer.press(&mut t.d,&mut t.v,&s,Key::CtrlEnter,18),Err(Problem::Unseen));
    let revised=t.v.image();stable(&seed,&revised);keep("revised",&revised[0]);
    assert_eq!(revised[DRAFT],manual[DRAFT]);
    assert!(!revised[0].windows(OTHER.len()).any(|w|w==OTHER.as_bytes()));
    s.clear();t.now=19;t.stop();keep("trace",t.history.as_bytes());
    let k=t.k.audit();let count=t.d.counts();
    println!("SESSION_TRACE issued={} state={} inputs={} clients={} shell={} lost=0 pending=0",
        k.issued,t.ignored,count.submitted,count.delivered.iter().sum::<u64>(),count.shell);
    drop(t);
    assert!(Vault::mount(ID+1,&revised).is_err());
    let mut reopened=Lab::attach(Vault::mount(ID,&revised).unwrap());
    assert!(reopened.v.read(grant).is_err());assert!(!reopened.d.local());
    reopened.start(false);assert_eq!(reopened.d.editor().unwrap().text(),AFTER);
    picture("reopened",&reopened.display());
    keep("export",reopened.d.editor().unwrap().text().as_bytes());
    reopened.stop();
    restore(&mut reopened.v);
    let restored=reopened.v.image();stable(&seed,&restored);keep("undo",&restored[0]);
    assert_eq!(revised[DRAFT],restored[DRAFT]);
    let mut last=Lab::attach(Vault::mount(ID,&restored).unwrap());
    last.start(false);assert_eq!(last.d.editor().unwrap().text(),MANUAL);last.stop();
    println!("SESSION_OK summary=3 topic=1 veto=1 stale=2 manual=2 approved=3 restored=4 sibling=preserved reopened=2 live=0");
}

#[test]
fn dirty_private_draft_and_cleared_generation_both_veto_old_quotes(){
    for cleared in [false,true]{
        let mut t=Lab::attach(volume());
        let r=t.start(false);
        t.enable();
        let mut s=Inspector::default();
        let quotes=cite(&mut t,&mut s,r);
        let w=t.v.approve(Right::Replace,NAME).unwrap();
        let c=&quotes.citations()[0];
        let mut naked=Review::default();
        let q=naked.invite(&mut t.v,&s,r,w,c,10).unwrap();
        naked.suggest(&mut t.v,&s,c,&answer(q),LINE,11).unwrap();
        let mut img=vec![0;WIDTH*HEIGHT];
        let mut target=Surface::new(&mut img,WIDTH,HEIGHT,WIDTH,PixelFormat::GOP_BGR).unwrap();
        let ticket=naked.draw(&mut t.v,&s,&mut target,12).unwrap();
        t.now=13;t.press(0,0x2d);
        if cleared {t.press(LCTRL,0x2c);assert_eq!(t.d.editor().unwrap().text(),BODY);}
        assert_eq!(t.v.draft().unwrap().1.is_none(),cleared);
        let before=t.v.image();
        assert_eq!(naked.choose(&mut t.v,&s,ticket,Key::CtrlEnter,14),Err(Problem::Stale));
        assert_eq!(before,t.v.image());
        assert_eq!(t.v.read(r).unwrap().1,BODY.as_bytes());
    }
}
#[test]
fn interrupted_note_survives_service_loss_with_manual_editing_and_model_unavailable(){
    let mut t=Lab::attach(volume());
    let initial=t.v.image();
    let r=t.start(false);
    t.enable();t.press(0,0x2d);
    let saved_draft=t.v.image();
    t.v.arm(0,0,Loss::Before);
    assert_eq!(t.save(),Err(work_shell::Fault::Service(Issue::Uncertain)));
    assert!(!t.v.live());
    assert!(t.v.read(r).is_err());
    let image=t.v.image();
    assert_eq!(image,saved_draft);assert_eq!(image[0],initial[0]);stable(&initial,&image);
    let mut t=Lab::attach(Vault::mount(ID,&image).unwrap());
    assert_eq!(t.press(LALT,3),Effect::Open(App::Notes));
    assert_eq!(t.d.editor().unwrap().text(),MANUAL);assert!(t.d.editor().unwrap().dirty());
    assert_eq!(t.d.editor().unwrap().file(),None);
    assert!(t.d.refresh(10,&sample(2,2)));
    assert_eq!(t.d.health(),Health::Down);
    let output=receive(&request(b"Show miss status"),None,11,true);
    assert_eq!(output.text(),b"model unavailable");
    assert_eq!(t.press(LALT,6),Effect::Open(App::Settings));
    assert_eq!(t.press(0,ENTER),Effect::Policy(Verdict::Denied));
    picture("unavailable",&t.display());
    assert!(t.d.issue(&t.v,10).is_none());t.press(LCTRL,CLOSE);
    assert_eq!(t.d.focus(),Some(App::Notes));
    t.press(0,0x2c);
    assert_eq!(t.d.editor().unwrap().text(),format!("{MANUAL}z"));
    assert_eq!(t.v.image()[0],initial[0]);
    let mounted=Vault::mount(ID,&t.v.image()).unwrap();
    let mut check=Lab::attach(mounted);
    assert_eq!(check.press(LALT,3),Effect::Open(App::Notes));
    assert_eq!(check.d.editor().unwrap().text(),format!("{MANUAL}z"));check.account();
    println!("SESSION_FALLBACK offline=1 interrupted=1 recoveries=2 privileged=denied manual=1 unrequested=0");
}
#[test]
fn late_response_and_partial_preview_never_restore_access_or_replace_sibling(){
    for action in 0..8 {
        let mut t=Lab::attach(volume());let r=t.start(false);
        let mut s=Inspector::default();
        t.enable();
        let e=cite(&mut t,&mut s,r);
        let c=&e.citations()[0];
        let before=t.v.image();
        let mut p=prepare(&mut t,&s,r,c);
        match action{
            0=>{t.v.deny(r);}
            1=>{t.v.expire();}
            2=>{t.v.read_only();}
            3=>{assert!(t.d.refresh(10,&sample(2,2)));assert!(t.d.refresh(10,&sample(3,6)));assert!(!t.d.local());}
            4=>{s.clear();}
            5=>{
                let mut buf=vec![1;WIDTH*HEIGHT];
                assert_eq!(p.show(&mut t.d,&mut t.v,&s,13,&mut buf,|f|f.len()-1),Err(Problem::Unseen));
                assert!(buf.iter().all(|&w|w==0));
            }
            6=>{t.d.input(&mut t.v,10,Input::Disconnect).unwrap();}
            _=>{t.press(LALT,6);t.press(0,ENTER);t.display();
                assert_eq!(t.press(LCTRL,ENTER),Effect::Policy(Verdict::Disabled));}
        }
        let result=p.press(&mut t.d,&mut t.v,&s,Key::CtrlEnter,16);
        assert_eq!(result,Err(if action==5{Problem::Unseen}else{Problem::Stale}));
        assert_eq!(before,t.v.image());
    }
    println!("SESSION_DENY grant=3 epoch=2 removed=1 transfer=1 disconnect=1 unintended=0");
}
#[test]
fn queue_loss_latched_buttons_and_repeated_keys_cannot_confirm(){
    for mode in 0..5{
        let mut t=Lab::attach(volume());
        t.start(false);t.press(0,0x2d);
        if mode==3 {t.press(LCTRL,0x1f);}else{t.press(LCTRL,CLOSE);}
        t.display();assert!(t.d.modal());
        let before=t.v.image();
        match mode {
            0=>{for _ in 0..40{t.k.keyboard(0x2d);t.k.keyboard(0xad);}
                assert!(t.k.audit().lost>0 && t.k.audit().retired>0);}
            1=>{for b in [0xc9,45,92]{t.k.mouse(b);}}
            2=>t.k.mouse(0),
            _=>t.k.interrupt(),
        }
        assert!(t.k.blocked());
        let guard=t.k.next().unwrap();assert_eq!(guard.input,Some(Input::Disconnect));
        t.d.input(&mut t.v,10,guard.input.unwrap()).unwrap();assert!(!t.d.modal());
        t.k.keyboard(ENTER);assert!(t.k.next().is_none());
        let a=t.k.audit();assert_eq!(a.issued,a.desktop+a.retired+a.lost);
        assert_eq!(before,t.v.image());assert_eq!(t.d.editor().unwrap().text(),MANUAL);
        t.d.verify_focus().unwrap();
    }
    let mut t=Lab::attach(volume());
    t.press(LALT,6);
    t.k.keyboard(ENTER);t.drain();assert!(t.d.awaiting());t.display();
    t.k.keyboard(LCTRL);t.k.keyboard(ENTER);t.drain();
    assert!(t.d.awaiting()&&!t.d.local());t.account();
    println!("SESSION_LOSS poisoned=5 auto_repeat=ignored hidden_confirmation=0");
}
#[test]
fn stale_pointer_up_cannot_reach_reopened_canvas_or_old_approval(){
    let mut t=Lab::attach(volume());let before=t.v.image();
    t.press(LALT,4);let first=t.d.receipt(App::Canvas).unwrap();t.display();
    t.pointer(860,240,false);t.packet(0,0,true);
    assert!(t.d.marks().iter().any(|&row|row!=0));
    t.d.input(&mut t.v,10,Input::Disconnect).unwrap();
    t.press(LCTRL,CLOSE);t.press(LALT,4);
    let second=t.d.receipt(App::Canvas).unwrap();
    assert_ne!(first.window,second.window);assert_ne!(first.input,second.input);
    assert_ne!(first.pixels,second.pixels);
    t.display();
    t.packet(0,0,false);
    assert_eq!(t.d.marks(),[0;32]);assert_eq!(before,t.v.image());
    assert_eq!(t.press(LCTRL,CLOSE),Effect::Closed(App::Canvas));
    assert_eq!(t.d.resources().unwrap(),(0,0));t.d.verify_focus().unwrap();
}
