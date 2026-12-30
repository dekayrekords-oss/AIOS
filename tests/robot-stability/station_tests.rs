use work_station::{Pending,Refusal,Ticket,Bus,SLOT};
use work_path::{Firmware,Profile,profile,requested};
use work_store::{fixture,Owner,SECTORS};
use work_runtime::Project;
use aios_storage_block::{BlockDevice,BlockInfo,BlockError,SyncError};
use desktop_apps::notes_client::Home;
use vault::Vault;
use std::sync::{Arc,atomic::{AtomicUsize,Ordering::SeqCst}};

const ID:&str="project-v1-0123456789abcdef0123456789abcdef";
const LABEL:[u8;16]=[1,35,69,103,137,171,205,239,1,35,69,103,137,171,205,239];
const BLOCK:u32=0x1042_1af4;
const LEGACY:u32=0x1001_1af4;
#[derive(Clone)]
struct Fw{dir:Vec<u8>,choice:Vec<u8>,boot:Vec<u8>,key:u16,p:usize}
fn entry(size:u32,key:u16,name:&str)->Vec<u8>{
    let mut s=size.to_be_bytes().to_vec();
    s.extend(key.to_be_bytes());s.extend([0,0]);s.extend(name.as_bytes());
    s.resize(64,0);s
}
impl Fw{
    fn make(v:&str)->Self {
        let mut dir=3u32.to_be_bytes().to_vec();
        dir.extend(entry(23,0x21,"etc/boot-fail-wait"));
        dir.extend(entry(v.len() as u32,0x22,"opt/meow.workspace"));
        dir.extend(entry(7,0x83,"opt/aios.boot"));
        Self{dir,choice:v.as_bytes().to_vec(),boot:b"desktop".to_vec(),key:0,p:0}
    }
}
impl Firmware for Fw{
    fn select(&mut self,key:u16){self.key=key;self.p=0;}
    fn byte(&mut self)->u8{
        let bytes:&[u8]=match self.key{
            0=>b"QEMU",0x19=>&self.dir,0x22=>&self.choice,0x83=>&self.boot,_=>&[]};
        self.p+=1;
        bytes.get(self.p-1).copied().unwrap_or(0)
    }
}
fn ticket()->Ticket{
    let mut fw=Fw::make(ID);
    let p=Pending::inspect(&mut fw).unwrap();
    p.confirm(&mut fw,true,false).unwrap()
}
#[derive(Default)]
struct Counts{reads:AtomicUsize,writes:AtomicUsize,flushes:AtomicUsize,dropped:AtomicUsize}
struct Mock{counts:Arc<Counts>,data:Vec<u8>,readonly:bool,count:u64,size:u32}
impl Drop for Mock{
    fn drop(&mut self){self.counts.dropped.fetch_add(1,SeqCst);}
}
impl BlockDevice for Mock{
    fn info(&self)->BlockInfo{BlockInfo{sector_count:self.count,sector_size:self.size}}
    fn read_only(&self)->bool{self.readonly}
    fn read_sector(&mut self,l:u64,b:&mut[u8])->Result<(),BlockError>{
        self.counts.reads.fetch_add(1,SeqCst);let i=l as usize*512;
        b.copy_from_slice(&self.data[i..i+512]);Ok(())
    }
    fn write_sector(&mut self,l:u64,b:&[u8])->Result<(),BlockError>{
        assert!((1..SECTORS-1).contains(&l));
        self.counts.writes.fetch_add(1,SeqCst);let i=l as usize*512;
        self.data[i..i+512].copy_from_slice(b);Ok(())
    }
    fn flush(&mut self)->Result<(),SyncError>{self.counts.flushes.fetch_add(1,SeqCst);Ok(())}
}
struct Port{
    ids:[u32;256],calls:usize,opens:usize,flip:usize,ok:bool,
    unit:Option<Mock>,counts:Arc<Counts>,
}
impl Port{
    fn empty()->Self{
        let mut ids=[u32::MAX;256];ids[(SLOT*8)as usize]=BLOCK;
        Self{ids,calls:0,opens:0,flip:usize::MAX,ok:true,unit:None,counts:Arc::new(Counts::default())}
    }
    fn new()->Self{
        let mut p=Self::empty();
        let v=Vault::seed(7,&[("hello.txt",b"Known data")]).unwrap();
        let data=fixture(Owner::new(LABEL,7).unwrap(),&v.image()).unwrap();
        p.unit=Some(Mock{counts:p.counts.clone(),data,readonly:false,count:SECTORS,size:512});
        p
    }
    fn no_publish(&self){
        assert_eq!(self.counts.writes.load(SeqCst),0);
        assert_eq!(self.counts.flushes.load(SeqCst),0);
        assert_eq!(self.counts.dropped.load(SeqCst),0);
    }
    fn refuse(&mut self,r:Refusal){
        let out:Result<Option<Project>,_>=ticket().open(self);
        assert_eq!(out.err(),Some(r));self.no_publish();
    }
}
impl Bus for Port{
    type Unit=Mock;
    fn identity(&mut self,d:u32,f:u32)->u32{
        let pos=(d*8+f)as usize;
        assert_eq!(self.calls%256,pos);self.calls+=1;
        if self.calls==self.flip{return if pos==40{0}else{LEGACY};}
        self.ids[pos]
    }
    fn attach_slot(&mut self)->Option<(Mock,bool)>{
        assert_eq!(self.calls,512);self.opens+=1;
        Some((self.unit.take()?,self.ok))
    }
}

#[test]
fn legacy_and_projects_are_distinct(){
    let mut f=Fw::make("workspace-v1");let mut b=Port::new();
    assert!(requested(&mut f));
    let t=Pending::inspect(&mut f).unwrap().confirm(&mut f,true,false).unwrap();
    assert!(!t.mounted());assert!(t.open(&mut b).unwrap().is_none());
    assert_eq!((b.calls,b.opens),(0,0));
    let mut g=Fw::make(ID);
    assert!(!requested(&mut g));
    assert_eq!(profile(&mut g),Some(Profile::Project(LABEL)));
    assert!(ticket().mounted());
}

#[test]
fn exact_hex_or_refuse(){
    for s in ["project-v1-00000000000000000000000000000000","PROJECT-v1-0123456789abcdef0123456789abcdef",
        "project-v1-0123456789ABCDEF0123456789abcdef","workspace-v2","project-v1-","desktop",""]{
        assert_eq!(profile(&mut Fw::make(s)),None);
    }
    let mut n=0;let mut good=0;
    for i in 0..ID.len(){
        for k in 0..=255u8{
            let mut f=Fw::make(ID);f.choice[i]=k;
            let v=profile(&mut f);
            let legal=if i<11{ID.as_bytes()[i]==k}else{b"0123456789abcdef".contains(&k)};
            assert_eq!(v.is_some(),legal);good+=usize::from(v.is_some());
            n+=1;
        }
    }
    assert_eq!((n,good),(11008,523));
    println!("PROFILE_BYTES cases=11008 accepted=523 bound=43");
}

#[test]
fn no_stale_reinterpretation_after_firmware(){
    for (desktop,assistant) in [(false,false),(false,true),(true,true)]{
        let mut f=Fw::make(ID);let p=Pending::inspect(&mut f).unwrap();
        assert_eq!(p.confirm(&mut f,desktop,assistant).err(),Some(Refusal::Mode));
    }
    for change in 0..7{
        let mut f=Fw::make(ID);let p=Pending::inspect(&mut f).unwrap();
        match change{
            0=>f.choice[11]=b'a',1=>f.choice[17]=b'G',2=>f.boot[0]=b'D',
            3=>f=Fw::make("workspace-v1"),4=>f.dir[0]=1,5=>f.dir[4+6]=1,
            _=>f.dir[4+64+5]=0x83,
        }
        assert_eq!(p.confirm(&mut f,true,false).err(),Some(Refusal::Changed));
    }
}

#[test]
fn directory_faults_in_selected_route(){
    for name in ["opt/meow.workspace","opt/aios.boot","opt/aios.assistant","opt/unrelated"]{
        let mut f=Fw::make(ID);f.dir[3]=4;f.dir.extend(entry(7,0x80,name));
        assert!(Pending::inspect(&mut f).is_err());
    }
    for i in 0..6{
        let mut f=Fw::make(ID);
        match i{
            0=>f.dir[4+3+64]=42,1=>f.dir[4+3+64]=44,2=>f.dir[4+64+6]=1,
            3=>f.dir[4+64+63]=1,4=>f.dir[4+64+5]=0x10,_=>f.dir[4+128+3]=6,
        }
        assert_eq!(Pending::inspect(&mut f).err(),Some(Refusal::Firmware));
    }
}

#[test]
fn require_exactly_the_expected_function(){
    let mut n=0;
    for i in 0..256{
        if i==40{continue;}
        for id in [BLOCK,LEGACY]{
            let mut b=Port::empty();b.ids[i]=id;
            b.refuse(Refusal::Inventory);assert_eq!(b.opens,0);n+=1;
        }
    }
    for id in [LEGACY,0,u32::MAX,0x1042_1234,0x1041_1af4]{
        let mut b=Port::empty();b.ids[40]=id;
        b.refuse(Refusal::Inventory);assert_eq!(b.opens,0);n+=1;
    }
    assert_eq!(n,515);println!("PROFILE_PCI refusals=515 attachments=0");
}

#[test]
fn repeated_inventory_before_and_after_claim(){
    for i in 1..=512{
        let mut b=Port::empty();b.flip=i;b.refuse(Refusal::Inventory);
        assert_eq!(b.opens,0);
    }
    for i in [513,553,768,769,809,1024]{
        let mut b=Port::new();b.flip=i;b.refuse(Refusal::Inventory);
        assert_eq!(b.opens,1);
        assert_eq!(b.counts.reads.load(SeqCst)>0,i>768);
    }
    println!("PROFILE_CHANGE pre=512 post=6 writes=0");
}

#[test]
fn no_attach_or_feature_downgrades(){
    let mut empty=Port::empty();empty.refuse(Refusal::Attach);
    assert_eq!(empty.opens,1);
    for i in 0..6{
        let mut p=Port::new();let u=p.unit.as_mut().unwrap();
        match i{
            0=>u.size=4096,1=>u.count-=1,2=>u.count+=1,3=>u.size=0,4=>u.readonly=true,_=>p.ok=false,
        }
        p.refuse(Refusal::Features);
        assert_eq!(p.counts.reads.load(SeqCst),0);
    }
}

#[test]
fn corrupt_headers_and_bad_banks_never_initialize(){
    for pos in [0,8,345*512+8,3*512,3*512+177,174*512-1]{
        let mut p=Port::new();p.unit.as_mut().unwrap().data[pos]^=1;
        p.refuse(Refusal::Volume);
        assert_eq!(p.opens,1);
    }
    let mut p=Port::new();
    let mut f=Fw::make("project-v1-0123456789abcdef0123456789abcde0");
    let t=Pending::inspect(&mut f).unwrap().confirm(&mut f,true,false).unwrap();
    assert_eq!(t.open(&mut p).err(),Some(Refusal::Volume));
    p.no_publish();
}

#[test]
fn admitted_handle_publishes_one_snapshot(){
    let mut p=Port::new();
    p.ids[73]=0x1041_1af4;
    let mut store=ticket().open(&mut p).unwrap().unwrap();
    assert_eq!((p.calls,p.opens),(1024,1));p.no_publish();
    assert_eq!((store.version(),store.user()),(1,7));
    let mut v=Vault::mount(7,&store.image().unwrap()).unwrap();
    let stamp=v.draft().unwrap().0;
    v.checkpoint(stamp,Some("My project")).unwrap();
    assert_eq!(store.commit(1,&v.image()).unwrap(),2);
    assert_eq!(p.counts.flushes.load(SeqCst),4);
    assert_eq!(p.counts.writes.load(SeqCst),173);
    drop(store);
    assert_eq!(p.counts.dropped.load(SeqCst),0);
    println!("PROFILE_ADMIT inventory=1024 attached=1 sectors=173 barriers=4 reclaimed=0");
}
