//! F04. The stable and volatile sector sets are deliberately different.
//! No network, host filesystem, real block interface or physical drives.
use aios_exfat::format::{layout,write_volume};
use aios_exfat::{ExFatFilesystem,TieredFs};
use aios_storage_block::{BlockDevice,BlockInfo,BlockError,SyncError};
use aios_vfs::{FileSystem,OpenFlags,Path,VfsError,SeekFrom};
use std::{collections::BTreeMap,sync::{Arc,Mutex}};

type Layers=BTreeMap<u64,[u8;512]>;
#[derive(Default)]
struct State {
    stable:Layers, volatile:Layers,
    reads:usize, writes:usize, flushes:usize, full:bool, offline:bool,
    stop:Option<(usize,bool)>,
}
#[derive(Clone)]
struct Ram { count:u64,state:Arc<Mutex<State>> }
impl BlockDevice for Ram {
    fn info(&self)->BlockInfo {BlockInfo{sector_size:512,sector_count:self.count}}
    fn read_sector(&mut self,lba:u64,out:&mut [u8])->Result<(),BlockError>{
        if lba>=self.count || out.len()!=512{return Err(BlockError::InvalidArg);}
        let mut s=self.state.lock().unwrap();
        if s.offline{return Err(BlockError::ReadError);}
        s.reads+=1;
        out.copy_from_slice(s.volatile.get(&lba).or_else(||s.stable.get(&lba)).unwrap_or(&[0;512]));
        Ok(())
    }
    fn write_sector(&mut self,lba:u64,b:&[u8])->Result<(),BlockError>{
        if lba>=self.count || b.len()!=512{return Err(BlockError::InvalidArg);}
        let mut s=self.state.lock().unwrap();
        if s.full || s.offline{return Err(BlockError::WriteError);}
        s.writes+=1;
        s.volatile.insert(lba,b.try_into().unwrap());
        Ok(())
    }
    fn flush(&mut self)->Result<(),SyncError>{
        let mut s=self.state.lock().unwrap();
        s.flushes+=1;
        if s.offline{return Err(SyncError::DeviceError);}
        if s.stop==Some((s.flushes,false)) {
            s.offline=true;
            return Err(SyncError::DeviceError);
        }
        let mut arrived=std::mem::take(&mut s.volatile);
        s.stable.append(&mut arrived);
        if s.stop==Some((s.flushes,true)){
            s.offline=true;
            return Err(SyncError::DeviceError);
        }
        Ok(())
    }
}
impl Ram {
    fn fresh()->Self {
        let l=layout(9,3,1024);
        let mut m=Self{count:l.volume_length,state:Arc::default()};
        write_volume(&mut m,&l,0x45000001).unwrap();
        m.flush().unwrap();
        m
    }
    fn restart(&self)->Self {
        let stable=self.state.lock().unwrap().stable.clone();
        Self{count:self.count,state:Arc::new(Mutex::new(State{stable,..Default::default()}))}
    }
    fn raw(&self)->ExFatFilesystem {ExFatFilesystem::open(Box::new(self.clone())).unwrap()}
    fn tier(&self,budget:usize)->TieredFs {TieredFs::new(self.raw(),budget)}
    fn reads(&self)->usize {self.state.lock().unwrap().reads}
    fn writes(&self)->usize {self.state.lock().unwrap().writes}
    fn start(&self,fault:Option<(usize,bool)>) {
        let mut s=self.state.lock().unwrap();s.flushes=0;s.stop=fault;
    }
    fn stable(&self)->Layers{self.state.lock().unwrap().stable.clone()}
}
const TARGET:&str="/Control.txt";
const PEER:&str="/Camera.txt";
const OLD:&[u8]=b"previous acknowledged document";
const OTHER:&[u8]=b"untouched calibration\n";
fn p(name:&str)->Path {Path::parse(name).unwrap()}
fn add(fs:&mut impl FileSystem,name:&str,bytes:&[u8]) {
    let h=fs.open(&p(name),OpenFlags::CREATE).unwrap();
    assert_eq!(fs.write(h,bytes),Ok(bytes.len()));
    fs.close(h).unwrap();
}
fn bytes(fs:&mut impl FileSystem,name:&str)->Vec<u8>{
    let h=fs.open(&p(name),OpenFlags::READ).unwrap();
    let mut data=Vec::new();let mut chunk=[0;4703];
    loop {
        let n=fs.read(h,&mut chunk).unwrap();
        if n==0 {break;}
        data.extend_from_slice(&chunk[..n]);
    }
    fs.close(h).unwrap();data
}
fn initial()->Ram {
    let m=Ram::fresh();
    let mut raw=m.raw();
    add(&mut raw,TARGET,OLD);
    add(&mut raw,PEER,OTHER);
    assert!(m.state.lock().unwrap().volatile.is_empty());
    m.restart()
}
fn rewrite(t:&mut TieredFs,value:&[u8])->Result<(),VfsError> {
    let h=t.open(&p(TARGET),OpenFlags::TRUNCATE)?;
    assert_eq!(t.write(h,value)?,value.len());
    t.close(h)
}
#[test]
fn warm_reads_do_not_touch_storage_and_clean_eviction_is_reversible(){
    let m=initial();
    let weights:Vec<_>=(0..2*1024*1024usize).map(|n|(n.wrapping_mul(29)>>7)as u8).collect();
    let name="/Fixture.gguf";
    add(&mut m.raw(),name,&weights);
    let mut t=m.tier(2*1024*1024);
    let start=m.reads();let writes=m.writes();
    assert_eq!(bytes(&mut t,name),weights);
    let cold=m.reads()-start;
    assert!(cold>=4096);
    assert_eq!(t.cached_bytes(),t.cache_budget());
    assert_eq!(t.dirty_entries(),0);
    let now=m.reads();
    for _ in 0..3 {assert_eq!(bytes(&mut t,name),weights);}
    assert_eq!(m.reads(),now);
    assert_eq!(bytes(&mut t,PEER),OTHER);
    assert!(!t.is_cached(&p(name)));
    let prior=m.reads();
    assert_eq!(bytes(&mut t,name),weights);
    let reload=m.reads()-prior;
    assert!(reload>=4096 && t.is_cached(&p(name)));
    assert_eq!(writes,m.writes());
    t.flush_cache().unwrap();
    assert_eq!((t.cached_bytes(),t.dirty_bytes(),t.dirty_entries()),(0,0,0));
    assert_eq!(bytes(&mut m.restart().raw(),name),weights);
    println!("TIER_READ bytes={} cold={cold} warm=0 repeats=3 reload={reload} writes=0",weights.len());
}

#[test]
fn dirty_data_is_not_stable_and_empty_truncate_is_still_dirty(){
    let m=initial();
    let mut t=m.tier(4096);
    let h=t.open(&p(TARGET),OpenFlags::TRUNCATE).unwrap();
    assert_eq!((t.dirty_entries(),t.dirty_bytes()),(1,0));
    assert_eq!(t.write(h,b"new"),Ok(3));
    assert_eq!((t.cached_bytes(),t.dirty_bytes(),t.dirty_entries()),(3,3,1));
    assert_eq!(bytes(&mut m.restart().raw(),TARGET),OLD);
    t.close(h).unwrap();
    assert_eq!((t.dirty_entries(),t.cached_bytes()),(0,3));
    assert_eq!(bytes(&mut m.restart().raw(),TARGET),b"new");
    let h=t.open(&p(TARGET),OpenFlags::TRUNCATE).unwrap();
    assert_eq!((t.dirty_entries(),t.dirty_bytes()),(1,0));
    t.close(h).unwrap();
    assert_eq!(bytes(&mut m.restart().raw(),TARGET),b"");
    assert_eq!(bytes(&mut m.restart().raw(),PEER),OTHER);
}

#[test]
fn failed_eviction_reports_over_budget_and_retains_both_dirty_payloads(){
    let m=initial();let mut t=m.tier(8);
    let a=t.open(&p("/A"),OpenFlags::CREATE).unwrap();
    t.write(a,b"aaaa").unwrap();
    let b=t.open(&p("/B"),OpenFlags::CREATE).unwrap();
    t.write(b,b"bbbb").unwrap();
    m.state.lock().unwrap().full=true;
    let before=m.stable();
    assert_eq!(t.write(b,b"cccc"),Err(VfsError::Io));
    assert_eq!((t.cache_budget(),t.cached_bytes(),t.dirty_bytes(),t.dirty_entries()),(8,12,12,2));
    assert_eq!(t.seek(b,SeekFrom::Current(0)),Ok(8));
    assert!(t.flush_cache().is_err());
    assert_eq!(before,m.stable());
    assert_eq!(bytes(&mut m.restart().raw(),TARGET),OLD);
    assert_eq!(bytes(&mut m.restart().raw(),PEER),OTHER);
    m.state.lock().unwrap().full=false;
    t.close(b).unwrap();t.close(a).unwrap();
    t.flush_cache().unwrap();
    let mut raw=m.restart().raw();
    assert_eq!(bytes(&mut raw,"/A"),b"aaaa");
    assert_eq!(bytes(&mut raw,"/B"),b"bbbbcccc");
    assert_eq!((t.cached_bytes(),t.dirty_bytes()),(0,0));
    println!("TIER_PRESSURE budget=8 dirty=12 pending=2 cursor=8 retry=restored");
}

#[test]
fn unrelated_temp_lookalikes_and_directories_keep_their_own_bytes(){
    let m=initial();let stable="/.TIER-TMP-1-CONTROL.TXT";
    let directory="/.tier-tmp-2-Control.txt";
    let dirty="/.TIER-TMP-3-Control.txt";
    {
        let mut raw=m.raw();
        add(&mut raw,stable,b"valuable longer preexisting object");
        raw.create_dir(&p(directory)).unwrap();
        add(&mut raw,&format!("{directory}/Child.txt"),b"inside");
    }
    let mut t=m.tier(4096);
    let h=t.open(&p(dirty),OpenFlags::CREATE).unwrap();
    t.write(h,b"cached").unwrap();
    rewrite(&mut t,b"ok").unwrap();
    assert_eq!((t.dirty_bytes(),t.dirty_entries()),(6,1));
    assert_eq!(t.disk_stat(&p(dirty)),Err(VfsError::NotFound));
    t.close(h).unwrap();
    let mut raw=m.restart().raw();
    assert_eq!(bytes(&mut raw,stable),b"valuable longer preexisting object");
    assert_eq!(bytes(&mut raw,&format!("{directory}/Child.txt")),b"inside");
    assert_eq!(bytes(&mut raw,dirty),b"cached");
    assert_eq!(bytes(&mut raw,TARGET),b"ok");
    assert_eq!(bytes(&mut raw,PEER),OTHER);
    assert_eq!(raw.read_dir(&p("/")).unwrap().len(),5);
}

#[test]
fn bounded_probe_refuses_a_full_collision_set_and_preserves_dirty_retry(){
    let m=initial();
    let names:Vec<_>=(1..=32).map(|i|format!("/.tier-tmp-{i}-Control.txt")).collect();
    let mut raw=m.raw();
    for name in &names {add(&mut raw,name,name.as_bytes());}
    drop(raw);
    let before=m.stable();
    let mut t=m.tier(1024);
    let writes=m.writes();
    assert_eq!(rewrite(&mut t,b"replacement"),Err(VfsError::AlreadyExists));
    assert_eq!(m.writes(),writes);
    assert_eq!(m.stable(),before);
    assert_eq!((t.dirty_entries(),t.dirty_bytes()),(1,11));
    t.flush_cache().unwrap();
    let mut raw=m.restart().raw();
    for name in &names {assert_eq!(bytes(&mut raw,name),name.as_bytes());}
    assert_eq!(bytes(&mut raw,TARGET),b"replacement");
    println!("TIER_COLLISION probes=32 prior=32 changed=0 retry=1");
}

#[test]
fn stop_on_read_error_without_adopting_or_publishing_any_sibling(){
    let m=initial();let mut t=m.tier(1024);
    let h=t.open(&p(TARGET),OpenFlags::TRUNCATE).unwrap();
    t.write(h,b"changed").unwrap();
    let before=m.stable();let w=m.writes();
    m.state.lock().unwrap().offline=true;
    assert_eq!(t.close(h),Err(VfsError::Io));
    assert_eq!(m.writes(),w);
    assert_eq!(m.stable(),before);
    assert_eq!((t.dirty_entries(),t.dirty_bytes()),(1,7));
    m.state.lock().unwrap().offline=false;
    t.flush_cache().unwrap();
    assert_eq!(bytes(&mut m.restart().raw(),TARGET),b"changed");
}

#[test]
fn each_flush_loss_reopens_without_a_truncated_acknowledged_file(){
    let base=initial();
    let mut total=0;let mut old=0;let mut published=0;
    for next in [b"short".to_vec(),vec![0x7c;13121]] {
        let ok=base.restart();
        let mut tier=ok.tier(16384);
        ok.start(None);
        rewrite(&mut tier,&next).unwrap();
        assert_eq!(tier.dirty_entries(),0);
        assert_eq!(bytes(&mut ok.restart().raw(),TARGET),next);
        let steps=ok.state.lock().unwrap().flushes;
        assert!(steps>=2);
        for point in 1..=steps {
            for applied in [false,true] {
                let m=base.restart();
                let mut t=m.tier(16384);
                m.start(Some((point,applied)));
                assert!(rewrite(&mut t,&next).is_err(),"unreported failure {point}/{steps}");
                assert!(m.state.lock().unwrap().offline);
                assert_eq!((t.dirty_entries(),t.dirty_bytes()),(1,next.len()));
                drop(t);
                let mut raw=m.restart().raw();
                let got=bytes(&mut raw,TARGET);
                assert!(got==OLD || got==next,"partial image {point}/{steps}");
                assert_eq!(bytes(&mut raw,PEER),OTHER);
                if got==OLD {old+=1;} else {published+=1;}
                total+=1;
            }
        }
    }
    assert!(old>0 && published>0);
    println!("TIER_FLUSH cuts={total} old={old} new={published} partial=0");
}
