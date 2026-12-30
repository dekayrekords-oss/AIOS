use aios_ps2kbd::{Decoder,InputEvent as E,InputQueue,InputConsumer};
use aios_storage_block::{BlockInfo,BlockError,BlockDevice,BoxBlockDevice,SyncError};
use aios_vfs::selected::Right;
use desktop_apps::{notes_client::Home,wm::HEAP_PIXELS};
use work_runtime::{Session,State,Stop,Project};
use work_store::{Store,Owner,fixture,SECTORS};
use work_path::{Output,Mode,Format,Drain,Reason,Feed};
use work_shell::{App,W,H};
use work_owner::{Batch,Device,Notice};
use std::{io::Write,sync::{Arc,Mutex},collections::VecDeque};
use vault::Vault;

const USER:u64=7;
const KEY:[u8;16]=[81;16];
const DOC:&str="notes.txt";
const SECOND:&str="routes.txt";
const ORIGINAL:&[u8]=b"Previous shift\n";
const OTHER:&[u8]=b"Keep these routes";
const OPEN:u8=28;
const HOLD:u8=29;
const LEAVE:u8=16;
const SAVE:u8=31;
const WORD:&[u8]=&[35,163,23,151];

fn mode()->&'static str{if cfg!(debug_assertions){"checked"}else{"optimized"}}
fn output(tag:&str,bytes:&[u8]){
    let dest=std::path::Path::new(env!("CARGO_TARGET_DIR")).join(format!("mount-{tag}-{}",mode()));
    let mut out=std::fs::File::options().write(true).create_new(true).open(dest).unwrap();
    out.write_all(bytes).unwrap();out.sync_all().unwrap();
}
struct Media{
    durable:Vec<u8>,cache:Vec<u8>,flush:u64,write:u64,read:u64,die:u64,readonly:bool,
}
#[derive(Clone)]
struct Disk(Arc<Mutex<Media>>);
impl Disk{
    fn seed(user:u64)->Self{
        let v=Vault::seed(user,&[(DOC,ORIGINAL),(SECOND,OTHER)]).unwrap();
        let durable=fixture(Owner::new(KEY,user).unwrap(),&v.image()).unwrap();
        Self(Arc::new(Mutex::new(Media{cache:durable.clone(),durable,flush:0,write:0,read:0,die:0,readonly:false})))
    }
    fn mount(&self,user:u64)->Project{
        let owner=Owner::new(KEY,user).unwrap();
        {let mut m=self.0.lock().unwrap();m.cache=m.durable.clone();}
        let disk:BoxBlockDevice=Box::new(self.clone());
        Store::open(disk,owner).unwrap()
    }
    fn io(&self)->(u64,u64,u64){
        let m=self.0.lock().unwrap();(m.read,m.write,m.flush)
    }
    fn die(&self,n:u64){
        let mut m=self.0.lock().unwrap();m.die=m.flush+n;
    }
    fn bytes(&self)->Vec<u8>{self.0.lock().unwrap().durable.clone()}
    fn vault(&self)->Vault{
        Vault::mount(USER,&self.mount(USER).image().unwrap()).unwrap()
    }
}
impl BlockDevice for Disk{
    fn info(&self)->BlockInfo{BlockInfo{sector_count:SECTORS,sector_size:512}}
    fn read_only(&self)->bool{self.0.lock().unwrap().readonly}
    fn read_sector(&mut self,lba:u64,out:&mut [u8])->Result<(),BlockError>{
        let start=lba as usize*512;
        let mut m=self.0.lock().unwrap();m.read+=1;
        out.copy_from_slice(&m.cache[start..start+512]);Ok(())
    }
    fn write_sector(&mut self,lba:u64,bytes:&[u8])->Result<(),BlockError>{
        assert!((1..SECTORS-1).contains(&lba));
        let start=lba as usize*512;
        let mut m=self.0.lock().unwrap();assert!(!m.readonly);m.write+=1;
        m.cache[start..start+512].copy_from_slice(bytes);Ok(())
    }
    fn flush(&mut self)->Result<(),SyncError>{
        let mut m=self.0.lock().unwrap();m.flush+=1;
        if m.flush==m.die{return Err(SyncError::Timeout);}
        m.durable=m.cache.clone();Ok(())
    }
}
fn read(v:&mut Vault,name:&str)->Vec<u8>{
    let g=v.approve(Right::Read,name).unwrap();
    v.read(g).unwrap().1
}
fn chord(m:u8,k:u8)->[u8;4]{[m,k,k|128,m|128]}
struct Ui{q:InputQueue,s:Session,now:u64,layer:Vec<u32>}
impl Ui{
    fn start(disk:&Disk)->Self{
        let q=InputQueue::new();
        let s=Session::resume(q.audit(),&HEAP_PIXELS,disk.mount(USER)).unwrap();
        let mut r=Self{q,s,now:0,layer:Vec::new()};
        assert_eq!(r.send(&[]),State::Ready);
        r
    }
    fn attempt(&mut self,bytes:&[u8],n:usize)->Result<State,Stop>{
        let mut d=Decoder::new();self.now+=1;
        for &b in bytes{
            if let Some(e)=d.push(b){self.q.push(E::Key(e));}
        }
        assert_eq!((d.malformed(),d.spurious_releases(),d.prefix_restarts()),(0,0,0));
        let batch:Vec<_>=std::iter::from_fn(||self.q.pop_for(InputConsumer::Desktop)).collect();
        self.s.turn(self.now,&batch,self.q.audit(),|buf|{
            self.layer.clear();self.layer.extend_from_slice(buf);n
        })
    }
    fn send(&mut self,b:&[u8])->State{self.attempt(b,W*H).unwrap()}
    fn key(&mut self,k:u8)->State{self.send(&[k,k|128])}
    fn ctrl(&mut self,k:u8)->State{self.send(&chord(HOLD,k))}
    fn launch(&mut self,n:u8)->State{self.send(&chord(56,n+1))}
    fn allow(&mut self)->State{assert_eq!(self.send(&[]),State::Question);self.ctrl(OPEN)}
    fn file(&mut self,name:&str){
        self.launch(1);self.key(19);
        for _ in 0..8{
            if self.s.inspect().files().unwrap().selected().unwrap().name==name{return;}
            self.key(36);
        }
        panic!("row missing");
    }
    fn open(&mut self,name:&str){
        self.file(name);assert_eq!(self.key(OPEN),State::Question);
        assert_eq!(self.allow(),State::Ready);
    }
    fn edit(&mut self){
        self.open(DOC);self.ctrl(30);self.send(WORD);
        assert_eq!(self.s.inspect().editor().unwrap().text(),"hi");
    }
    fn quit(mut self){
        assert_eq!(self.ctrl(LEAVE),State::Question);
        assert_eq!(self.allow(),State::Exited);
        assert_eq!(self.attempt(&[],W*H),Err(Stop::Ended));
    }
    fn frame(&self,tag:&str){
        assert_eq!(self.layer.len(),W*H);
        output(tag,&self.layer.iter().flat_map(|p|p.to_le_bytes()).collect::<Vec<_>>());
    }
}

#[test]
fn saved_note_after_new_owner(){
    let d=Disk::seed(USER);
    let mut a=Ui::start(&d);
    a.frame("home");
    assert_eq!(a.s.project_version(),Some(1));
    a.edit();
    assert_eq!(a.s.project_version(),Some(2));
    assert_eq!(d.io().2,4);
    assert_eq!(a.ctrl(SAVE),State::Question);
    a.frame("confirm");
    assert_eq!(a.allow(),State::Ready);
    assert_eq!(a.s.project_version(),Some(3));
    assert_eq!(d.io().2,8);
    a.frame("saved");
    output("volume",&d.bytes());
    let final_bytes=d.bytes();
    a.quit();
    assert_eq!(final_bytes,d.bytes());
    let mut b=Ui::start(&d);
    assert_eq!(b.s.project_version(),Some(3));
    assert_eq!(b.s.focus(),None);
    b.open(DOC);
    let e=b.s.inspect().editor().unwrap();
    assert_eq!(e.text(),"hi");assert!(!e.dirty() && e.file().is_some());
    b.frame("reopened");
    b.quit();
    let mut after=d.vault();
    assert_eq!(read(&mut after,DOC),b"hi");
    assert_eq!(read(&mut after,SECOND),OTHER);
    assert!(after.draft().unwrap().1.is_none());
    assert_eq!(final_bytes,d.bytes());assert_eq!(d.io().2,8);
    println!("MOUNT_NOTE versions=3 flushes=8 replaced=1 sibling=unchanged clean=1");
}

#[test]
fn crash_recovery_is_a_new_unsaved_document(){
    let d=Disk::seed(USER);
    let mut a=Ui::start(&d);
    a.edit();
    drop(a);
    let mut v=d.vault();
    assert_eq!(v.draft().unwrap().1.as_deref(),Some(b"hi".as_slice()));
    assert_eq!(read(&mut v,DOC),ORIGINAL);
    drop(v);
    let mut b=Ui::start(&d);
    b.launch(2);
    let e=b.s.inspect().editor().unwrap();
    assert_eq!(e.text(),"hi");
    assert!(e.file().is_none() && e.saved_draft() && e.dirty());
    b.frame("draft");
    assert_eq!(b.ctrl(SAVE),State::Question);
    b.key(30);
    assert_eq!(b.allow(),State::Ready);
    b.quit();
    let mut after=d.vault();
    assert_eq!(read(&mut after,DOC),ORIGINAL);
    assert_eq!(read(&mut after,"a.txt"),b"hi");
    assert!(after.draft().unwrap().1.is_none());
    println!("MOUNT_DRAFT crash=1 new_name=1 replacement_grant=0");
}

#[test]
fn saved_canvas_reloaded_from_the_volume(){
    let d=Disk::seed(USER);
    let mut a=Ui::start(&d);
    a.launch(3);a.key(57);
    let marks=a.s.inspect().marks();
    assert_ne!(marks,[0;32]);
    a.ctrl(SAVE);a.key(30);
    assert_eq!(a.allow(),State::Question);
    assert_eq!(a.s.project_version(),Some(1));
    assert_eq!(a.allow(),State::Ready);
    assert_eq!(a.s.project_version(),Some(2));
    a.quit();
    let mut b=Ui::start(&d);
    b.open("a.pbm");
    assert_eq!(b.s.focus(),Some(App::Canvas));
    assert_eq!(b.s.inspect().marks(),marks);
    b.frame("drawing");b.quit();
    let file=read(&mut d.vault(),"a.pbm");
    assert_eq!(file.len(),2089);
    assert_eq!(file.iter().filter(|x|**x==49).count(),2);
    println!("MOUNT_CANVAS bytes=2089 saved=1 equal=1");
}

#[test]
fn idle_selection_and_cancel_do_no_storage_io(){
    let d=Disk::seed(USER);
    let mut a=Ui::start(&d);
    let before=d.io();
    for _ in 0..1000{a.send(&[]);}
    a.file(DOC);
    a.key(OPEN);a.key(1);
    a.open(SECOND);a.ctrl(30);
    a.ctrl(LEAVE);a.key(1);
    a.quit();
    assert_eq!(d.io(),before);
    println!("MOUNT_IDLE empty=1000 selection=1 cancel=1 reads=0 writes=0 flushes=0");
}

#[test]
fn readonly_or_other_account_never_falls_back(){
    for user in [USER,12]{
        let d=Disk::seed(user);
        if user==USER{d.0.lock().unwrap().readonly=true;}
        let result=Session::resume(InputQueue::new().audit(),&HEAP_PIXELS,d.mount(user));
        assert_eq!(result.err(),Some(Stop::Volume));
        assert_eq!(d.io().1,0);
    }
    let d=Disk::seed(USER);
    let v:BoxBlockDevice=Box::new(d.clone());
    assert!(matches!(Store::open(v,Owner::new([1;16],USER).unwrap()),Err(work_store::Fault::Identity)));
    assert_eq!(d.io().1,0);
}

#[test]
fn cut_each_barrier_withhold_every_acknowledgement(){
    let mut states=[0,0];
    for n in 1..=4{
        let d=Disk::seed(USER);
        let mut a=Ui::start(&d);
        a.edit();a.ctrl(SAVE);a.send(&[]);
        let before=a.s.frames();a.layer.clear();
        d.die(n);
        assert_eq!(a.attempt(&chord(HOLD,OPEN),W*H),Err(Stop::Volume));
        assert_eq!(a.s.stopped(),Some(Stop::Volume));
        assert_eq!(a.s.project_version(),None);
        assert_eq!(a.s.frames(),before);
        assert!(a.layer.is_empty());
        let io=d.io();
        assert_eq!(a.attempt(&chord(HOLD,OPEN),W*H),Err(Stop::Volume));
        assert_eq!(d.io(),io);
        drop(a);
        let mut v=d.vault();
        let seen=read(&mut v,DOC);
        assert_eq!(read(&mut v,SECOND),OTHER);
        let draft=v.draft().unwrap().1;
        if n<4{
            assert_eq!(seen,ORIGINAL);
            assert_eq!(draft.as_deref(),Some(b"hi".as_slice()));
            states[0]+=1;
        }else{
            assert_eq!(seen,b"hi");assert!(draft.is_none());states[1]+=1;
        }
    }
    assert_eq!(states,[3,1]);
    println!("MOUNT_CUT barriers=4 saved_frames=0 old=3 new=1 mixed=0");
}
#[test]
fn failed_draft_cannot_claim_success(){
    let d=Disk::seed(USER);let mut a=Ui::start(&d);
    a.launch(2);let initial=d.bytes();d.die(1);a.layer.clear();
    assert_eq!(a.attempt(WORD,W*H),Err(Stop::Volume));
    assert_eq!(a.s.stopped(),Some(Stop::Volume));assert!(a.layer.is_empty());
    assert_eq!(initial,d.bytes());
    assert_eq!(d.io().1,0);
}

#[test]
fn changed_binding_or_readonly_at_publication(){
    for swap in [false,true]{
        let d=Disk::seed(USER);let mut a=Ui::start(&d);
        a.edit();a.ctrl(SAVE);a.send(&[]);
        {let mut m=d.0.lock().unwrap();
            if swap{m.cache[8]^=1;m.durable[8]^=1;}else{m.readonly=true;}
        }
        let before=d.io();let content=d.bytes();a.layer.clear();
        assert_eq!(a.attempt(&chord(HOLD,OPEN),W*H),Err(Stop::Volume));
        assert!(a.layer.is_empty());assert_eq!(before.1,d.io().1);
        assert_eq!(before.2,d.io().2);assert_eq!(content,d.bytes());
    }
}

#[test]
fn display_failure_after_commit_never_repeats_save(){
    let d=Disk::seed(USER);let mut a=Ui::start(&d);
    a.edit();a.ctrl(SAVE);a.send(&[]);let frames=a.s.frames();
    assert_eq!(a.attempt(&chord(HOLD,OPEN),W*H-1),Err(Stop::Transfer));
    assert_eq!(a.s.frames(),frames);
    assert_eq!(a.s.project_version(),Some(3));
    assert_eq!(a.attempt(&chord(HOLD,OPEN),W*H),Err(Stop::Transfer));
    assert_eq!(d.io().2,8);
    drop(a);
    assert_eq!(read(&mut d.vault(),DOC),b"hi");
}

struct Host{
    disk:Disk,deny:bool,calls:usize,ended:usize,ready:usize,frames:usize,
    q:InputQueue,now:u64,inputs:VecDeque<Vec<u8>>,
}
impl Host{
    fn new(disk:&Disk,deny:bool)->Self{
        Self{disk:disk.clone(),deny,calls:0,ended:0,ready:0,frames:0,q:InputQueue::new(),now:0,
            inputs:VecDeque::from([vec![],vec![],chord(56,3).to_vec(),WORD.to_vec(),
                chord(HOLD,LEAVE).to_vec(),vec![],chord(HOLD,OPEN).to_vec()])}
    }
}
impl Output for Host{
    fn mode(&self)->Option<Mode>{
        Some(Mode{width:W,height:H,stride:W,identity:4096,bytes:W*H*4,format:Format::Bgr})
    }
    fn write(&mut self,_m:Mode,_x:usize,y:usize,p:&[u32])->usize{
        if y==0{self.frames+=1;}
        p.len()
    }
}
impl Device for Host{
    fn acquire(&mut self)->bool{true}
    fn disarm(&mut self){self.ended+=1;}
    fn project(&mut self)->Result<Option<Project>,Reason>{
        self.calls+=1;
        if self.deny{return Err(Reason::Session(Stop::Volume));}
        Ok(Some(self.disk.mount(USER)))
    }
    fn notify(&mut self,n:Notice){if n==Notice::Ready{self.ready+=1;}}
    fn read(&mut self,b:&mut Batch)->Option<(usize,Drain)>{
        let mut scan=Decoder::new();
        for code in self.inputs.pop_front()?{
            if let Some(e)=scan.push(code){self.q.push(E::Key(e));}
        }
        let mut n=0;
        while let Some(e)=self.q.pop_for(InputConsumer::Desktop){b[n]=e;n+=1;}
        Some((n,Drain{audit:self.q.audit(),feed:Feed::default(),neutral:true}))
    }
    fn tick(&mut self)->u64{self.now+=1000;self.now}
    fn wait(&mut self){}
}
#[test]
fn owner_supplies_mounted_volume_once(){
    let d=Disk::seed(USER);
    let mut h=Host::new(&d,false);
    let r=work_owner::run(&mut h,&HEAP_PIXELS,1_000_000);
    assert_eq!(r.outcome,Ok(()));assert!(r.cleared);
    assert_eq!((h.calls,h.ended,h.ready),(1,1,1));assert!(h.frames>=3);
    assert!(h.inputs.is_empty());
    assert_eq!(d.vault().draft().unwrap().1.as_deref(),Some(b"hi".as_slice()));
    println!("MOUNT_OWNER handed=1 ready=1 draft=1 disarmed=1");
}
#[test]
fn owner_failure_leaves_blank_surface(){
    for deny in [true,false]{
        let d=Disk::seed(USER);
        let mut h=Host::new(&d,deny);
        if !deny{d.die(1);}
        let r=work_owner::run(&mut h,&HEAP_PIXELS,1_000_000);
        assert_eq!(r.outcome,Err(Reason::Session(Stop::Volume)));
        assert!(r.cleared);
        assert_eq!((h.calls,h.ended,h.ready),(1,1,usize::from(!deny)));
    }
}
