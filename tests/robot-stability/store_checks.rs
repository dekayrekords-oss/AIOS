use aios_storage_block::{BlockDevice,BlockInfo,BlockError,MemoryBlock,SyncError};
use aios_vfs::selected::Right;
use desktop_apps::notes_client::{Destination,Home};
use work_store::{fixture,Fault,Owner,Store,SECTORS};
use vault::{Vault,Image};
use std::sync::{Arc,atomic::{AtomicBool,Ordering}};

const OWNER:u64=41;
const FIRST:&str="Sensor calibration.txt";
const OTHER:&str="Other.txt";
const SECTOR:usize=512;
const SIDE:&[u8]=b"unchanged\n";
fn id()->Owner{Owner::new([7;16],OWNER).unwrap()}
fn initial()->Vault{Vault::seed(OWNER,&[(FIRST,b"initial"),(OTHER,SIDE)]).unwrap()}
fn raw(v:&Vault)->Vec<u8>{fixture(id(),&v.image()).unwrap()}
fn device(b:&[u8])->MemoryBlock{MemoryBlock::new(b.to_vec(),512)}
fn reopen(b:&[u8])->Store<MemoryBlock>{Store::open(device(b),id()).unwrap()}
fn rebind(img:&Image)->Vault{Vault::mount(OWNER,img).unwrap()}
fn revise(v:&mut Vault,text:&str){
    let read=v.approve(Right::Read,FIRST).unwrap();
    let (f,_)=v.read(read).unwrap();
    let write=v.approve(Right::Replace,FIRST).unwrap();
    v.store(write,Destination::Replace(f.revision),text).unwrap();
}
fn check(img:&Image,note:&[u8]){
    let mut v=rebind(img);
    for (name,expected) in [(FIRST,note),(OTHER,SIDE)]{
        let g=v.approve(Right::Read,name).unwrap();
        assert_eq!(v.read(g).unwrap().1,expected);
    }
}
fn rejected(b:&[u8],owner:Owner,why:Fault){
    assert_eq!(Store::open(device(b),owner).err(),Some(why));
}
fn crc(b:&[u8])->u32{
    let mut x=!0u32;
    for &v in b{
        x^=v as u32;
        for _ in 0..8{x=(x>>1)^((0u32.wrapping_sub(x&1))&0xedb88320);}
    }
    !x
}
fn fix(b:&mut [u8]){
    let c=crc(&b[..508]);b[508..512].copy_from_slice(&c.to_le_bytes());
}

#[test]
fn applies_files_and_draft_without_leases(){
    let mut v=initial();
    let mut s=reopen(&raw(&v));
    assert_eq!((s.version(),s.user(),s.writable()),(1,OWNER,true));
    let granted=v.approve(Right::Read,OTHER).unwrap();
    revise(&mut v,"first change");
    let (n,_)=v.draft().unwrap();
    v.checkpoint(n,Some("private unsaved")).unwrap();
    assert_eq!(s.commit(1,&v.image()),Ok(2));
    assert_eq!(s.commit(1,&v.image()),Err(Fault::Changed));
    assert_eq!(s.commit(2,&v.image()),Ok(2));
    let first=s.finish();
    assert_eq!(first.flush_count(),4);
    let mut t=reopen(first.bytes());
    check(&t.image().unwrap(),b"first change");
    let mut w=rebind(&t.image().unwrap());
    let _reserved=w.approve(Right::Read,OTHER).unwrap();
    assert!(w.read(granted).is_err());
    let (stamp,draft)=w.draft().unwrap();
    assert_eq!(draft.as_deref(),Some(b"private unsaved".as_slice()));
    w.checkpoint(stamp,None).unwrap();revise(&mut w,"newer");
    assert_eq!(t.commit(2,&w.image()),Ok(3));
    let latest=t.finish();
    let latest=reopen(latest.bytes());
    assert_eq!(latest.version(),3);
    let img=latest.image().unwrap();
    check(&img,b"newer");
    assert_eq!(rebind(&img).draft().unwrap().1,None);
    println!("STORE_REMOUNT revisions=3 sibling=unchanged draft=restored cleared=1 expired=1");
}

#[test]
fn identity_shape_and_read_only(){
    let v=initial();let b=raw(&v);
    assert_eq!(b.len(),346*512);
    assert_eq!(Owner::new([0;16],OWNER),Err(Fault::Identity));
    assert_eq!(Owner::new([8;16],0),Err(Fault::Identity));
    rejected(&b,Owner::new([7;16],8).unwrap(),Fault::Identity);
    rejected(&b,Owner::new([2;16],OWNER).unwrap(),Fault::Identity);
    rejected(&b[..b.len()-512],id(),Fault::Geometry);
    rejected(&vec![0;b.len()],id(),Fault::Identity);
    for i in [0,512-1,b.len()-512,b.len()-1]{
        let mut wrong=b.clone();wrong[i]^=1;rejected(&wrong,id(),Fault::Identity);
    }
    assert_eq!(Store::open(MemoryBlock::sized(SECTORS,1024),id()).err(),Some(Fault::Geometry));
    let mut ro=device(&b);ro.set_read_only(true);
    let mut t=Store::open(ro,id()).unwrap();
    assert!(!t.writable());assert_eq!(t.commit(1,&v.image()),Err(Fault::ReadOnly));
    assert_eq!(t.image().unwrap(),v.image());
    let ro=t.finish();assert_eq!(ro.flush_count(),0);assert_eq!(ro.bytes(),b);
}

#[test]
fn refuse_noncanonical_vault(){
    let v=initial();let mut s=reopen(&raw(&v));
    let mut x=v.image();x.remove(1);
    let mut y=v.image();y[2].pop();
    let mut z=v.image();z[3][19*512-1]=0;
    let foreign=Vault::seed(22,&[(FIRST,b"other")]).unwrap().image();
    for img in [x,y,z,foreign]{
        assert_eq!(fixture(id(),&img),Err(Fault::Corrupt));
        assert_eq!(s.commit(1,&img),Err(Fault::Corrupt));
    }
    assert_eq!(s.finish().bytes(),raw(&v));
}

#[test]
fn no_fallback_on_damaged_newest(){
    let mut v=initial();let mut s=reopen(&raw(&v));
    revise(&mut v,"second");s.commit(1,&v.image()).unwrap();
    let mut b=s.finish().bytes().to_vec();
    for i in [174*512,175*512,345*512-1]{
        b[i]^=1;rejected(&b,id(),Fault::Corrupt);b[i]^=1;
    }
    b[512+2]^=1;assert_eq!(reopen(&b).version(),2);
    b[1024+2]^=1;rejected(&b,id(),Fault::Corrupt);
    let mut c=raw(&v);
    c[512+48]^=1;fix(&mut c[512..1024]);
    rejected(&c,id(),Fault::Corrupt);
    let mut t=raw(&v);
    t[512+40]=7;fix(&mut t[512..1024]);
    rejected(&t,id(),Fault::Corrupt);
}

#[test]
fn generation_does_not_wrap(){
    let mut v=initial();let mut b=raw(&v);
    for l in [1,2]{
        let sel=&mut b[l*512..(l+1)*512];
        sel[40..48].copy_from_slice(&u64::MAX.to_le_bytes());fix(sel);
    }
    let mut t=reopen(&b);
    revise(&mut v,"long history");
    assert_eq!(t.commit(u64::MAX,&v.image()),Err(Fault::Exhausted));
    assert!(!t.writable());assert_eq!(t.image().err(),Some(Fault::Retired));
    assert_eq!(t.finish().bytes(),b);
}
// A volatile cache and separately durable bytes. An interrupted operation can
// lose all unflushed writes, persist a prefix after earlier completions, or
// reach stable storage and still report an error.
#[derive(Clone,Copy,Eq,PartialEq,Debug)]
enum Cut{Before,Prefix,After}
struct Bus{
    stable:Vec<u8>,cache:Vec<u8>,target:usize,cut:Cut,step:usize,writes:Vec<u64>,
    swap:Arc<AtomicBool>,fail_read_at:Option<usize>,broken:bool,
}
impl Bus{
    fn new(b:&[u8],target:usize,cut:Cut)->Self{
        Self{stable:b.to_vec(),cache:b.to_vec(),target,cut,step:0,writes:Vec::new(),
            swap:Arc::new(AtomicBool::new(false)),fail_read_at:None,broken:false}
    }
    fn hit(&mut self)->bool{
        assert!(!self.broken);
        self.step+=1;
        self.broken=self.step==self.target;
        self.broken
    }
}
impl BlockDevice for Bus{
    fn info(&self)->BlockInfo{BlockInfo{sector_size:512,sector_count:SECTORS}}
    fn read_sector(&mut self,lba:u64,out:&mut [u8])->Result<(),BlockError>{
        assert!(!self.broken);
        if self.fail_read_at==Some(self.step){return Err(BlockError::ReadError);}
        let i=lba as usize*SECTOR;
        out.copy_from_slice(&self.cache[i..i+512]);
        if self.swap.load(Ordering::SeqCst)&&lba==0{out[8]^=1;}
        Ok(())
    }
    fn write_sector(&mut self,lba:u64,b:&[u8])->Result<(),BlockError>{
        assert!((1..SECTORS-1).contains(&lba));self.writes.push(lba);
        let i=lba as usize*SECTOR;
        if self.hit(){
            match self.cut{
                Cut::Before=>{}
                Cut::Prefix=>{
                    self.stable.copy_from_slice(&self.cache);
                    self.stable[i..i+80].copy_from_slice(&b[..80]);
                }
                Cut::After=>{
                    self.stable.copy_from_slice(&self.cache);
                    self.stable[i..i+512].copy_from_slice(b);
                }
            }
            return Err(BlockError::WriteError);
        }
        self.cache[i..i+512].copy_from_slice(b);Ok(())
    }
    fn flush(&mut self)->Result<(),SyncError>{
        if self.hit(){
            match self.cut{
                Cut::Before=>{}
                Cut::Prefix=>{
                    for (i,p) in self.cache.chunks_exact(512).enumerate().step_by(2){
                        self.stable[i*512..i*512+512].copy_from_slice(p);
                    }
                }
                Cut::After=>self.stable.copy_from_slice(&self.cache),
            }
            return Err(SyncError::Timeout);
        }
        self.stable.copy_from_slice(&self.cache);Ok(())
    }
}

#[test]
fn replaced_label_and_failed_reads(){
    let mut v=initial();let b=raw(&v);revise(&mut v,"later");let img=v.image();
    let bus=Bus::new(&b,0,Cut::Before);let flag=Arc::clone(&bus.swap);
    let mut s=Store::open(bus,id()).unwrap();
    flag.store(true,Ordering::SeqCst);
    assert_eq!(s.commit(1,&img),Err(Fault::Identity));
    assert!(s.finish().writes.is_empty());
    for at in [1,173,175,177]{
        let mut bus=Bus::new(&b,0,Cut::Before);bus.fail_read_at=Some(at);
        let mut t=Store::open(bus,id()).unwrap();
        let expected=if at<175{Fault::Io}else{Fault::Ambiguous};
        assert_eq!(t.commit(1,&img),Err(expected));
        assert_eq!(t.commit(1,&img),Err(Fault::Retired));
        let medium=t.finish();
        let again=reopen(&medium.stable);
        assert_eq!(again.image().unwrap(),if at<175{initial().image()}else{img.clone()});
    }
}

#[test]
fn interrupt_every_mutation_in_both_directions(){
    let mut v=initial();let mut b=raw(&v);
    let mut total=0;let mut old=0;let mut new=0;
    for (generation,text,first) in [(1,"one",174),(2,"two",3)]{
        let original=v.image();revise(&mut v,text);let desired=v.image();
        let mut s=Store::open(Bus::new(&b,0,Cut::Before),id()).unwrap();
        assert_eq!(s.commit(generation,&desired),Ok(generation+1));
        let good=s.finish();
        assert_eq!(good.step,177);
        let mut writes:Vec<u64>=(first..first+171).collect();writes.extend([1,2]);
        assert_eq!(good.writes,writes);
        let on_disk=reopen(&good.stable);
        assert_eq!(on_disk.image().unwrap(),desired);
        for at in 1..=good.step{
            for cut in [Cut::Before,Cut::Prefix,Cut::After]{
                let mut t=Store::open(Bus::new(&b,at,cut),id()).unwrap();
                let reason=if at>=174{Fault::Ambiguous}else{Fault::Io};
                assert_eq!(t.commit(generation,&desired),Err(reason),"{generation} {at} {cut:?}");
                assert_eq!(t.commit(generation,&desired),Err(Fault::Retired));
                let disk=t.finish();
                assert!(disk.broken);assert_eq!(disk.step,at);
                assert_eq!(disk.writes.as_slice(),&writes[..disk.writes.len()]);
                assert_eq!(disk.stable[0..512],b[0..512]);
                assert_eq!(disk.stable[345*512..],b[345*512..]);
                let fresh=reopen(&disk.stable);
                let advanced=at>=176||(at==174&&cut==Cut::After)||(at==175&&cut==Cut::After);
                assert_eq!(fresh.version(),generation+u64::from(advanced),"{generation} {at} {cut:?}");
                if advanced{new+=1;assert_eq!(fresh.image().unwrap(),desired);}
                else{old+=1;assert_eq!(fresh.image().unwrap(),original);}
                total+=1;
            }
        }
        b=good.stable;
    }
    assert_eq!((total,old,new),(1062,1046,16));
    println!("STORE_POWER attempts={total} old={old} new={new} mixed=0 both_banks=1");
}

#[test]
fn heal_torn_copy_before_reuse(){
    let mut v=initial();let b=raw(&v);revise(&mut v,"first");let first=v.image();
    let mut t=Store::open(Bus::new(&b,176,Cut::Prefix),id()).unwrap();
    assert_eq!(t.commit(1,&first),Err(Fault::Ambiguous));
    let torn=t.finish().stable;revise(&mut v,"second");let next=v.image();
    assert_eq!(reopen(&torn).image().unwrap(),first);
    for n in 1..=4{
        for cut in [Cut::Before,Cut::Prefix,Cut::After]{
            let mut p=Store::open(Bus::new(&torn,n,cut),id()).unwrap();
            assert!(p.commit(2,&next).is_err());
            let disk=p.finish();assert!(disk.broken);
            if n>=2{assert_eq!(disk.writes[0],2);}
            assert_eq!(reopen(&disk.stable).image().unwrap(),first);
        }
    }
    let mut t=Store::open(Bus::new(&torn,0,Cut::Before),id()).unwrap();
    assert_eq!(t.commit(2,&next),Ok(3));
    let final_copy=t.finish();
    assert_eq!(final_copy.step,179);
    assert_eq!(reopen(&final_copy.stable).image().unwrap(),next);
    println!("STORE_REPAIR attempts=12 current=12 mixed=0 reuse=1");
}
