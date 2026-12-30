use aios_ps2kbd::{Decoder,InputAudit,InputEvent as E,InputQueue,InputConsumer,MouseButton};
use aios_vfs::selected::Right;
use desktop_apps::{notes_client::Home,wm::HEAP_PIXELS};
use work_shell::{App,W,H};
use work_runtime::{Session,Stop,State};
use std::io::Write;
use vault::Vault;
const ENTER:u8=28;
const ESC:u8=1;
const CTRL:u8=29;
const ALT:u8=56;
fn scans(data:&[u8])->Vec<E>{
    let mut d=Decoder::new();
    let v=data.iter().filter_map(|b|d.push(*b).map(E::Key)).collect();
    assert_eq!((d.malformed(),d.spurious_releases(),d.prefix_restarts()),(0,0,0));
    v
}
fn pair(b:u8)->[u8;2]{[b,128|b]}
fn chord(m:u8,b:u8)->[u8;4]{[m,b,128|b,128|m]}
fn btn(pressed:bool)->E{E::Button{button:MouseButton::Left,pressed}}
fn mv(dx:i32,dy:i32)->E{E::PointerMove{dx,dy}}
struct Run {desk:Session,q:InputQueue,time:u64,last:Vec<u32>}
impl Run {
    fn blank()->Self{
        let q=InputQueue::new();
        Self{desk:Session::start(q.audit(),&HEAP_PIXELS).unwrap(),q,time:0,last:vec![]}
    }
    fn new()->Self{
        let mut r=Self::blank();
        assert_eq!(r.idle(),State::Ready);assert_eq!(r.last.len(),W*H);r
    }
    fn send(&mut self,v:&[E],count:usize)->Result<State,Stop>{
        self.time+=2;
        for &e in v{self.q.push(e);}
        let batch:Vec<_>=std::iter::from_fn(||self.q.pop_for(InputConsumer::Desktop)).collect();
        self.desk.turn(self.time,&batch,self.q.audit(),|frame|{
            self.last.clear();self.last.extend_from_slice(frame);count
        })
    }
    fn pass(&mut self,v:&[E])->State{self.send(v,W*H).unwrap()}
    fn raw(&mut self,data:&[u8])->State{self.pass(&scans(data))}
    fn key(&mut self,c:u8)->State{self.raw(&pair(c))}
    fn ctrl(&mut self,c:u8)->State{self.raw(&chord(CTRL,c))}
    fn alt(&mut self,n:u8)->State{self.raw(&chord(ALT,n+1))}
    fn idle(&mut self)->State{self.pass(&[])}
    fn confirm(&mut self)->State{
        assert_eq!(self.idle(),State::Question);self.ctrl(ENTER)
    }
    fn save(&self,tag:&str){
        let mode=if cfg!(debug_assertions){"checked"}else{"optimized"};
        let dest=std::path::Path::new(env!("CARGO_TARGET_DIR")).join(format!("live-{tag}-{mode}"));
        let mut f=std::fs::File::options().write(true).create_new(true).open(dest).unwrap();
        let bytes:Vec<_>=self.last.iter().flat_map(|p|p.to_le_bytes()).collect();
        f.write_all(&bytes).unwrap();f.sync_all().unwrap();
    }
    fn file(&self,name:&str)->Option<Vec<u8>>{
        let mut v=Vault::mount(7,&self.desk.snapshot()).unwrap();
        let g=v.approve(Right::Read,name).ok()?;
        Some(v.read(g).unwrap().1)
    }
    fn edit(&self)->&str{self.desk.inspect().editor().unwrap().text()}
    fn home(&mut self){
        self.alt(1);assert_eq!(self.desk.focus(),Some(App::Files));
        self.key(19); // R refreshes before use, even after a previous save.
    }
    fn open(&mut self){
        self.home();
        assert_eq!(self.key(ENTER),State::Question);
        assert_eq!(self.confirm(),State::Ready);
        assert_eq!(self.desk.focus(),Some(App::Notes));
    }
}
#[test]
fn new_note_typing_and_full_reopen(){
    let mut r=Run::new();r.save("start");r.alt(2);
    r.raw(&[35,163,23,151]);assert_eq!(r.edit(),"hi");
    let old=r.desk.snapshot();
    assert_eq!(r.ctrl(31),State::Question);
    r.raw(&[48,176,30,158,20,148]); // bat
    r.save("save");
    assert_eq!(r.ctrl(ENTER),State::Question);
    assert_eq!(old,r.desk.snapshot());
    assert_eq!(r.confirm(),State::Ready);
    assert_eq!(r.file("bat.txt").unwrap(),b"hi");
    assert!(!r.desk.inspect().editor().unwrap().dirty());
    assert_eq!(r.ctrl(17),State::Ready);
    r.home();
    let rows=r.desk.inspect().files().unwrap().entries();
    assert_eq!(rows.len(),3);
    for _ in 0..3{
        if r.desk.inspect().files().unwrap().selected().unwrap().name=="bat.txt"{break;}
        r.key(36);
    }
    assert_eq!(r.key(ENTER),State::Question);r.confirm();
    assert_eq!(r.edit(),"hi");
    println!("DESK_NOTE bytes=2 saved=1 reopened=1");
}
#[test]
fn read_replace_and_reopen_same_row(){
    let mut r=Run::new();let initial=r.desk.snapshot();
    r.home();r.key(ENTER);r.save("read");
    assert_eq!(r.ctrl(ENTER),State::Question);assert_eq!(r.desk.focus(),Some(App::Files));
    assert_eq!(r.key(ESC),State::Ready);
    assert_eq!(r.desk.inspect().files().unwrap().notice(),None);
    r.key(17); // A raw Files write request cannot mint a replace grant.
    assert_eq!(r.desk.state(),State::Ready);assert_eq!(initial,r.desk.snapshot());
    r.key(ENTER);r.confirm();
    assert!(r.edit().starts_with("FIELD NOTES"));
    r.ctrl(30);r.raw(&[35,163,23,151]);assert_eq!(r.edit(),"hi");
    assert_eq!(r.ctrl(31),State::Question);r.save("replace");
    assert_eq!(r.confirm(),State::Ready);
    let current=r.desk.snapshot();
    assert_ne!(current[0],initial[0]);assert_eq!(current[1..8],initial[1..8]);
    r.ctrl(17);r.open();assert_eq!(r.edit(),"hi");assert_eq!(current,r.desk.snapshot());
    assert_eq!(r.desk.occupied().unwrap().0,2);
}
#[test]
fn queue_barriers_and_release_edges(){
    let mut r=Run::new();let old=r.desk.snapshot();r.alt(2);r.key(30);
    let changes=r.desk.snapshot();assert_ne!(old,changes);
    let mut raw=chord(CTRL,17).to_vec();raw.extend(chord(CTRL,ENTER));
    assert_eq!(r.raw(&raw),State::Question);
    assert_eq!(r.ctrl(ENTER),State::Question);
    r.idle();r.pass(&[btn(true)]);r.ctrl(ENTER);
    assert_eq!(changes,r.desk.snapshot());assert_eq!(r.edit(),"a");
    r.pass(&[btn(false)]);r.key(ESC);
    assert_eq!(r.alt(1),State::Ready);assert_eq!(r.desk.focus(),Some(App::Files));
    r.alt(2);r.ctrl(17);assert_eq!(r.confirm(),State::Ready);
    assert_eq!(r.desk.focus(),Some(App::Files));
    assert!(Vault::mount(7,&r.desk.snapshot()).unwrap().draft().unwrap().1.is_none());
}
#[test]
fn named_drawing_needs_two_decisions(){
    let mut r=Run::new();r.alt(3);r.key(57);
    let initial=r.desk.snapshot();
    let before=r.desk.inspect().marks();assert_ne!(before,[0;32]);
    r.ctrl(31);r.key(30);r.idle();
    let mut repeated=chord(CTRL,ENTER).to_vec();repeated.extend(chord(CTRL,ENTER));
    assert_eq!(r.raw(&repeated),State::Question);assert_eq!(initial,r.desk.snapshot());
    assert_eq!(r.ctrl(ENTER),State::Question);assert_eq!(initial,r.desk.snapshot());
    r.key(ESC);assert_eq!(r.desk.inspect().drawing_name(),None);
    r.ctrl(31);r.key(30);assert_eq!(r.confirm(),State::Question);
    assert_eq!(r.confirm(),State::Ready);
    let file=r.file("a.pbm").unwrap();assert_eq!(file.len(),2089);
    assert_eq!(file.iter().filter(|x|**x==49).count(),2); // P1 header plus the mark
    assert_eq!(r.desk.inspect().drawing_name(),Some("a.pbm"));
    r.ctrl(17);r.home();r.key(34);
    for _ in 0..3{
        if r.desk.inspect().files().unwrap().selected().unwrap().name=="a.pbm"{break;}
        r.key(36);
    }
    r.key(ENTER);r.confirm();assert_eq!(r.desk.focus(),Some(App::Canvas));
    assert_eq!(r.desk.inspect().marks(),before);
    println!("DESK_SKETCH bytes=2089 reopened=1 confirmations=2");
}

#[test]
fn pointer_stays_with_original_tile(){
    let mut r=Run::new();
    r.pass(&[mv(194,342),btn(true),mv(280,0),btn(false)]);
    assert_eq!(r.desk.focus(),None);
    r.pass(&[btn(true)]);assert_eq!(r.desk.focus(),None);
    r.pass(&[btn(false)]);assert_eq!(r.desk.focus(),Some(App::Notes));
    r.pass(&[mv(-300,-310),btn(true),btn(false)]);
    assert_eq!(r.desk.focus(),Some(App::Files));
    r.pass(&[mv(i32::MAX,i32::MAX)]);r.pass(&[mv(i32::MIN,i32::MIN)]);
    assert_eq!(r.desk.focus(),Some(App::Files));
}
#[test]
fn destructive_exit_is_never_implicit(){
    let mut r=Run::new();r.alt(2);r.key(30);
    let before=r.desk.snapshot();
    let mut data=chord(CTRL,16).to_vec();data.extend(chord(CTRL,ENTER));
    assert_eq!(r.raw(&data),State::Question);r.save("exit");
    r.ctrl(ENTER);assert_eq!(r.desk.state(),State::Question);
    r.key(ESC);assert_eq!(r.edit(),"a");assert_eq!(r.desk.snapshot(),before);
    r.ctrl(16);assert_eq!(r.confirm(),State::Exited);
    assert_eq!(r.desk.stopped(),Some(Stop::Ended));
    assert_eq!(r.send(&scans(&pair(30)),W*H),Err(Stop::Ended));
    assert_eq!(r.desk.snapshot(),before);
}
#[test]
fn partial_paint_does_not_enable_access(){
    for count in [0,W*H-1,W*H+1]{
        let mut r=Run::new();r.home();let initial=r.desk.snapshot();
        let frame=r.desk.frames();
        assert_eq!(r.send(&scans(&pair(ENTER)),count),Err(Stop::Transfer));
        assert_eq!(r.desk.frames(),frame);assert_eq!(r.desk.stopped(),Some(Stop::Transfer));
        assert_eq!(r.send(&scans(&chord(CTRL,ENTER)),W*H),Err(Stop::Transfer));
        assert_eq!(r.desk.focus(),Some(App::Files));assert_eq!(initial,r.desk.snapshot());
    }
    let mut r=Run::new();
    r.alt(2);r.key(30);r.ctrl(31);r.key(30);r.idle();
    assert_eq!(r.send(&scans(&chord(CTRL,ENTER)),0),Err(Stop::Transfer));
    // The save had already been authorized by a prior complete frame.
    assert_eq!(r.file("a.txt").unwrap(),b"a");
    let after=r.desk.snapshot();
    assert_eq!(r.send(&scans(&chord(CTRL,ENTER)),W*H),Err(Stop::Transfer));
    assert_eq!(after,r.desk.snapshot());
}
#[test]
fn source_and_time_fail_closed(){
    assert!(Session::start(InputAudit{issued:1,..InputAudit::default()},&HEAP_PIXELS).is_err());
    let mut r=Run::blank();assert_eq!(r.send(&scans(&chord(ALT,3)),W*H),Err(Stop::Input));
    for error in 0..4{
        let mut r=Run::new();
        r.open();r.key(30);r.ctrl(31);r.idle();
        let pending=r.desk.snapshot();
        let mut v=scans(&chord(CTRL,ENTER));
        let stop=match error{
            0=>{r.time=0;Stop::Time}
            1=>{r.q.push(mv(1,0));r.q.pop().unwrap();Stop::Input}
            2=>{v.extend([mv(1,0);64]);Stop::Input}
            _=>{r.desk.interrupt();Stop::Input}
        };
        assert_eq!(r.send(&v,W*H),Err(stop));assert_eq!(r.send(&[],W*H),Err(stop));
        assert_eq!(r.desk.snapshot(),pending);
    }
}
#[test]
fn invalid_name_never_becomes_a_shorter_write(){
    let mut r=Run::new();r.alt(2);r.key(44);r.ctrl(31);
    let before=r.desk.snapshot();
    r.key(30);r.key(53); // a followed by slash
    assert_eq!(r.confirm(),State::Question);
    assert_eq!(r.desk.snapshot(),before);
    r.key(14);
    r.raw(&pair(30).repeat(24));
    assert_eq!(r.confirm(),State::Question);assert_eq!(r.desk.snapshot(),before);
    r.key(14);assert_eq!(r.confirm(),State::Ready);
    let target=format!("{}.txt","a".repeat(24));assert_eq!(r.file(&target).unwrap(),b"z");
    let original=r.desk.snapshot();r.key(45);
    r.raw(&[29,42,31,159,170,157]);
    r.raw(&pair(30).repeat(24));r.confirm();
    assert_eq!(r.file(&target).unwrap(),b"z");
    assert_eq!(r.desk.snapshot()[..8],original[..8]);
    assert!(r.desk.inspect().editor().unwrap().dirty());
}
#[test]
fn complete_desk_and_idle_stability(){
    let mut r=Run::new();
    for n in 1..=5{r.alt(n);}
    let (windows,bytes)=r.desk.occupied().unwrap();assert_eq!(windows,5);
    assert!(bytes>0 && bytes<=5*desktop_apps::clients::MAX_BYTES);
    assert_eq!(r.desk.focus(),Some(App::Settings));
    r.key(ENTER);assert!(!r.desk.inspect().local());
    assert!(r.desk.inspect().metrics().is_none());
    r.alt(4);assert_eq!(r.desk.focus(),Some(App::Monitor));
    r.alt(3);r.key(57);r.alt(1);r.key(ENTER);r.alt(2);
    r.raw(&[35,163,23,151]);r.save("desk");
    let before=r.desk.snapshot();let frames=r.desk.frames();
    for _ in 0..4096 {assert_eq!(r.idle(),State::Ready);}
    assert_eq!(r.desk.frames(),frames);assert_eq!(r.desk.snapshot(),before);
    println!("DESK_APPS windows={windows} charged={bytes} idle=4096 paints=0 session_size={}",core::mem::size_of::<Session>());
}

#[test]
fn refresh_requires_same_changing_directory_and_right(){
    use desktop_apps::{clients::MAX_BYTES,notes_client::Destination};
    use work_shell::{Desk,Cabinet};
    let mut a=Vault::seed(7,&[("test",b"old")]).unwrap();
    let mut b=Vault::seed(7,&[("test",b"old")]).unwrap();
    let old=a.approve(Right::List,"").unwrap();
    let other=b.approve(Right::List,"").unwrap();
    let mut d=Desk::new(&a,old,&HEAP_PIXELS,MAX_BYTES).unwrap();
    let same=a.approve(Right::List,"").unwrap();
    assert!(d.renew_directory(&mut a,old,same).is_err());
    d.watch_directory(&mut a).unwrap();
    assert!(d.watch_directory(&mut a).is_err());
    assert!(d.renew_directory(&mut a,old,same).is_err());
    let w=a.approve(Right::Create,"fresh").unwrap();
    a.store(w,Destination::Create,"new").unwrap();
    assert!(a.directory(old).unwrap().service.folder(old).is_err());
    let new=a.approve(Right::List,"").unwrap();
    let read=a.approve(Right::Read,"fresh").unwrap();
    assert!(d.renew_directory(&mut b,old,other).is_err());
    assert!(d.renew_directory(&mut a,old,other).is_err());
    assert!(d.renew_directory(&mut a,old,read).is_err());
    assert!(d.renew_directory(&mut a,same,new).is_err());
    assert!(d.renew_directory(&mut a,old,old).is_err());
    d.renew_directory(&mut a,old,new).unwrap();
    a.release(old).unwrap();
    assert!(d.renew_directory(&mut a,old,new).is_err());
    assert!(d.renew_directory(&mut a,new,old).is_err());
    assert!(a.directory(new).unwrap().service.folder(new).is_ok());
}
#[test]
fn background_listing_is_fresh_without_manual_reload(){
    let mut r=Run::new();r.open();
    let before=r.desk.inspect().files().unwrap().selected().unwrap().clone();
    r.key(30);r.ctrl(31);r.confirm();
    let after=r.desk.inspect().files().unwrap().selected().unwrap().clone();
    assert_eq!(before.name,after.name);assert_ne!(before.revision,after.revision);
    assert!(before.revision.same_object(after.revision));
    assert_eq!(after.revision.bytes,before.revision.bytes+1);
    let stable=r.desk.snapshot();
    r.ctrl(17);assert_eq!(r.desk.focus(),Some(App::Files));
    assert_eq!(r.key(ENTER),State::Question);r.confirm();assert!(r.edit().starts_with("aFIELD"));
    assert_eq!(stable,r.desk.snapshot());
    println!("REOPEN changed=1 stale=0 manual_refresh=0");
}
