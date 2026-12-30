//! One-way observation for the isolated memory session.
//! These readings carry no rights and do not participate in model admission.
use alloc::format;
use aios_text_render::Surface;
use desktop_apps::{look::Rgb,app_surface::{band,text,NIGHT,PANEL,SIDE,INK,MINT,AMBER,SOFT}};

const FRESH_MS:u64=1000;
pub const INTERVAL_MS:u64=500;

#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub struct Counters {
    pub cpus:usize,
    pub allocated_pages:u64,
    pub total_pages:u64,
    pub used_bytes:usize,
    pub heap_bytes:usize,
}
#[derive(Debug,Copy,Clone,PartialEq,Eq)]
pub struct Reading {
    pub counters:Counters,
    pub files:usize,
    pub slots:usize,
}
impl Reading {
    fn coherent(self)->bool{
        let c=self.counters;
        (1..=4096).contains(&c.cpus) && c.total_pages>0 && c.total_pages<=u64::MAX/4096 &&
        c.allocated_pages<=c.total_pages && c.heap_bytes!=0
            && c.used_bytes<=c.heap_bytes && self.slots>0 && self.files<=self.slots && self.slots<=4096
    }
}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum View { Offline, Stale, Snapshot(Reading) }
#[derive(Debug,Clone,Copy)]
pub struct Board { stamp:u64, read:Option<Reading> }
impl Board {
    pub fn new(stamp:u64,value:Option<Reading>)->Self{
        Self{stamp,read:value.filter(|r|r.coherent())}
    }
    pub fn view(&self,now:u64)->View{
        if now.checked_sub(self.stamp).is_none_or(|age|age>FRESH_MS){return View::Stale;}
        self.read.map_or(View::Offline,View::Snapshot)
    }
    pub fn stamp(&self)->u64{self.stamp}
    pub(super) fn draw(self,s:&mut Surface<'_>,now:u64,mounted:bool){
        s.clear(NIGHT.to_pixel(s.format()));
        let w=s.width();
        band(s,0,0,w,58,SIDE);
        text(s,24,24,235,"SYSTEM MONITOR",INK);
        text(s,w-207,24,190,if mounted{"PROJECT VOLUME"}else{"MEMORY WORKSPACE"},MINT);
        let status=self.view(now);
        let View::Snapshot(r)=status else{
            let label=if status==View::Stale{"Waiting for fresh readings"}else{"Counters unavailable"};
            text(s,24,104,w-48,label,AMBER);
            text(s,24,148,w-48,"No estimate is shown. Your apps can still run.",INK);
            text(s,24,184,w-48,"This session has no model worker.",SOFT);
            return;
        };
        let c=r.counters;
        text(s,24,85,178,"PROCESSORS",SOFT);
        text(s,202,85,w-230,&format!("{} online or parked",c.cpus),INK);
        let label=format!("{} / {} MiB allocated",mib(c.allocated_pages*4096),mib(c.total_pages*4096));
        metric(s,130,"PAGE POOL",&label,c.allocated_pages,c.total_pages,MINT);
        let heap=format!("{} / {} MiB in use",mib(c.used_bytes as u64),mib(c.heap_bytes as u64));
        metric(s,195,"KERNEL HEAP",&heap,c.used_bytes as u64,c.heap_bytes as u64,SOFT);
        let held=format!("{} / {} files {}",r.files,r.slots,if mounted{"on project volume"}else{"in session memory"});
        metric(s,260,"PROJECTS",&held,r.files as u64,r.slots as u64,AMBER);
        band(s,0,316,w,50,SIDE);
        band(s,24,337,8,8,MINT);
        text(s,43,337,242,"File service ready",INK);
        text(s,312,337,w-340,"Model worker offline",SOFT);
        text(s,24,388,322,&format!("Sample at {} ms",self.stamp),SOFT);
        text(s,351,388,w-370,if mounted{"Volume mounted"}else{"Changes stay in memory"},if mounted{MINT}else{AMBER});
    }
}
fn mib(b:u64)->alloc::string::String{
    let tenth=b as u128*10/1_048_576;
    format!("{}.{:01}",tenth/10,tenth%10)
}
fn metric(s:&mut Surface<'_>,y:usize,key:&str,label:&str,n:u64,total:u64,c:Rgb){
    let w=s.width();
    text(s,24,y,173,key,SOFT);
    text(s,202,y,w-224,label,INK);
    band(s,24,y+21,w-48,7,PANEL);
    let width=((w-48)as u128*n as u128/total as u128)as usize;
    if width>0{band(s,24,y+21,width,7,c);}
}
