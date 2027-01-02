//! Offline workspace. Privileged policy is a local admission check. It does
//! not assert anything about a remote worker or change boot configuration.
use alloc::format;
use core::sync::atomic::{AtomicUsize,Ordering};
use aios_text_render::Surface;
use desktop_apps::{look::Rgb,app_surface::{band,text,NIGHT,PANEL,SELECT,SIDE,INK,MINT,RED,AMBER,SOFT}};

const TTL:u64=1000;
static SERIAL:AtomicUsize=AtomicUsize::new(1);
fn serial()->Option<usize>{SERIAL.fetch_update(Ordering::Relaxed,Ordering::Relaxed,|n|n.checked_add(1)).ok()}

#[derive(Debug,Copy,Clone,PartialEq,Eq)]
pub enum Health { Ready, Down, Invalid, Stale, Clock, Unavailable }

#[derive(Debug,Clone,Copy)]
pub struct Sample {
    pub sequence:u64,pub stamp_ms:u64,pub cores:u32,pub cpu:u32,
    pub memory:u32,pub total:u32,pub free:u32,pub capacity:u32,
    pub read_only:bool,pub files:bool,pub worker:bool,
}
impl Sample {
    // Fixed length LE. Unknown flags, reserved fields, inconsistent ranges
    // and counter rollover are faults, never replacements for missing data.
    fn parse(src:&[u8])->Option<Self>{
        if src.len()!=48 || &src[..4]!=b"MON1" {return None;}
        let u=|n:usize|u32::from_le_bytes(src[n..n+4].try_into().unwrap());
        let flags=u(44);
        let s=Self{sequence:u64::from_le_bytes(src[4..12].try_into().ok()?),
            stamp_ms:u64::from_le_bytes(src[12..20].try_into().ok()?),
            cores:u(20),cpu:u(24),memory:u(28),total:u(32),free:u(36),capacity:u(40),
            read_only:flags&1!=0,files:flags&2!=0,worker:flags&4!=0};
        (flags<=7 && (1..=4096).contains(&s.cores) && s.cpu<=1000 && s.memory<=s.total &&
          s.total!=0 && s.free<=s.capacity && s.capacity!=0 && s.sequence!=0).then_some(s)
    }
}

/// A quote on this local session. A fresh gate check is needed before
/// submitting inputs and again before revealing any results.
#[derive(Debug)]
pub struct Permit(usize);
#[derive(Debug,Copy,Clone,PartialEq,Eq)]
pub enum Verdict { Asked, Kept, Enabled, Disabled, Denied }
#[derive(Debug)]
struct Prompt {on:bool, visible:bool, born:u64}

pub(super) struct Controls {
    now:u64, seq:u64, stamp:u64, data:Option<Sample>, reason:Health,
    admitted:Option<usize>, prompt:Option<Prompt>, pub verdict:Option<Verdict>,
}
impl Controls {
    pub fn new()->Self {Self{now:0,seq:0,stamp:0,data:None,reason:Health::Unavailable,
        admitted:None,prompt:None,verdict:None}}
    pub(super) fn observed_at(&self)->u64{self.now}
    pub fn sample(&self)->Option<Sample>{self.data}
    pub fn health(&self)->Health {self.reason}
    fn invalidate(&mut self,h:Health){
        self.reason=h;
        if h!=Health::Down {self.data=None;}
        if self.admitted.take().is_some() || self.prompt.is_some() {self.verdict=Some(Verdict::Denied);}
        self.prompt=None;
    }
    pub fn stop(&mut self){self.invalidate(Health::Unavailable);}
    pub fn tick(&mut self,now:u64)->bool {
        if now<self.now {self.invalidate(Health::Clock);return false;}
        self.now=now;
        if (self.data.is_some() || self.reason==Health::Ready) && now-self.stamp>TTL {self.invalidate(Health::Stale);}
        if self.prompt.as_ref().is_some_and(|p|now-p.born>10_000) {self.cancel();}
        true
    }
    pub fn offer(&mut self,now:u64,raw:&[u8])->bool{
        if !self.tick(now){return false;}
        // A private UART heartbeat carries only liveness. Never invent CPU
        // usage or disk capacity, and never read counters from the model.
        #[cfg(feature="startup")]
        if raw.len()==48 && &raw[..4]==b"AIP1" {
            let seq=u64::from_le_bytes(raw[4..12].try_into().unwrap());
            let stamp=u64::from_le_bytes(raw[12..20].try_into().unwrap());
            if raw[20..].iter().any(|&b|b!=0) {
                self.invalidate(Health::Invalid);
                return false;
            }
            if seq<=self.seq || stamp<self.stamp || stamp>now || now-stamp>TTL {
                self.invalidate(Health::Stale);
                return false;
            }
            self.stamp=stamp;
            self.seq=seq;
            self.data=None;
            self.reason=Health::Ready;
            return true;
        }
        let Some(next)=Sample::parse(raw) else {self.invalidate(Health::Invalid);return false;};
        if next.sequence<=self.seq || next.stamp_ms<self.stamp || next.stamp_ms>now ||
            now-next.stamp_ms>TTL { self.invalidate(Health::Stale);return false; }
        self.stamp=next.stamp_ms;
        self.seq=next.sequence;
        self.data=Some(next);
        if next.worker {self.reason=Health::Ready;}else{self.invalidate(Health::Down);}
        true
    }
    pub fn request(&self)->Option<Permit>{self.admitted.map(Permit)}
    pub fn current(&self,t:&Permit)->bool {self.admitted==Some(t.0)}
    pub fn enabled(&self)->bool {self.admitted.is_some()}
    pub fn modal(&self)->bool {self.prompt.is_some()}
    pub fn cancel(&mut self)->Verdict{
        self.prompt=None;self.verdict=Some(Verdict::Kept);Verdict::Kept
    }
    pub fn ask(&mut self)->Verdict{
        if self.modal(){return self.cancel();}
        let ans=if self.health()==Health::Ready {
            self.prompt=Some(Prompt{on:!self.enabled(),visible:false,born:self.now});Verdict::Asked
        }else{Verdict::Denied};
        self.verdict=Some(ans);ans
    }
    pub fn presented(&mut self,ok:bool) {
        if let Some(p)=&mut self.prompt {p.visible=ok;}
    }
    pub fn visible(&self)->bool {self.prompt.as_ref().is_some_and(|p|p.visible)}
    pub fn confirm(&mut self)->Verdict{
        let answer=match self.prompt.take(){
            Some(p) if p.visible && self.reason==Health::Ready && p.on!=self.enabled()=>{
                self.admitted=if p.on {serial()} else {None};
                if !p.on{Verdict::Disabled}else if self.enabled(){Verdict::Enabled}else{Verdict::Denied}
            }
            _=>Verdict::Denied,
        };
        self.verdict=Some(answer);answer
    }
}

fn meter(s:&mut Surface<'_>,y:usize,label:&str,amount:&str,used:u32,maximum:u32,tone:Rgb){
    text(s,26,y,160,label,SOFT);
    text(s,202,y,390,amount,INK);
    let w=s.width()-52;
    band(s,26,y+23,w,7,PANEL);
    band(s,26,y+23,(u64::from(used)*w as u64/u64::from(maximum))as usize,7,tone);
}
fn service(s:&mut Surface<'_>,x:usize,y:usize,label:&str,ok:bool){
    let c=if ok{MINT}else{RED};
    band(s,x,y,8,8,c);
    text(s,x+20,y,275,&format!("{label}   {}",if ok{"Available"}else{"Unavailable"}),c);
}
impl Controls {
    pub fn monitor(&self,s:&mut Surface<'_>){
        s.clear(NIGHT.to_pixel(s.format()));
        let w=s.width();
        band(s,0,0,w,62,SIDE);
        text(s,26,26,280,"SYSTEM MONITOR",INK);
        text(s,w-235,26,208,"OFFLINE   /   WORKSPACE",SOFT);
        #[cfg(feature="startup")]
        if self.data.is_none() && self.reason==Health::Ready {
            text(s,26,94,w-52,"Local model connected. Waiting for desktop counters.",INK);
            return;
        }
        let Some(d)=self.data else{
            text(s,26,94,w-52,&format!("Metrics unavailable   /   {:?}",self.reason),RED);
            text(s,26,142,w-52,"No current sample. Values and worker status are unknown.",INK);
            text(s,26,170,w-52,"Manual tools remain available. Local inference is off.",SOFT);
            return;
        };
        meter(s,94,"CPU",&format!("{} logical cores    {}.{}% busy",d.cores,d.cpu/10,d.cpu%10),d.cpu,1000,MINT);
        meter(s,166,"MEMORY",&format!("{} of {} MiB used",d.memory,d.total),d.memory,d.total,INK);
        let mode=if d.read_only{"Read only"}else{"Read / write"};
        meter(s,238,"STORAGE",&format!("{} of {} MiB free    {mode}",d.free,d.capacity),d.capacity-d.free,d.capacity,AMBER);
        band(s,0,302,w,62,SIDE);
        service(s,26,328,"Files",d.files); service(s,330,328,"Model worker",d.worker);
        text(s,26,394,350,&format!("Sample {}    {} ms old",d.sequence,self.now-d.stamp_ms),SOFT);
        text(s,390,394,242,if self.enabled(){"Local inference on"}else{"Local inference off"},MINT);
    }
    pub fn settings(&self,s:&mut Surface<'_>){
        s.clear(NIGHT.to_pixel(s.format()));
        let w=s.width();
        band(s,0,0,w,62,SIDE);
        text(s,26,26,324,"SETTINGS   /   LOCAL AI",INK);
        let on=self.enabled();
        text(s,w-168,26,160,if on{"ALLOWED"}else{"OFF"},if on{MINT}else{AMBER});
        if let Some(p)=&self.prompt{
            text(s,26,94,512,if p.on{"Allow local inference in this workspace?"}else{"Turn off local inference in this workspace?"},INK);
            let effect=if p.on{"Allow new local requests while the worker is available."}
                else{"Block new requests and invalidate pending answers."};
            text(s,26,134,570,effect,SOFT);
            text(s,26,164,570,"No network or file permission is added.",SOFT);
            band(s,26,234,255,54,PANEL);band(s,310,234,296,54,SELECT);
            text(s,44,257,215,"Esc   Keep current",INK);
            text(s,328,257,265,if p.on{"Ctrl + Enter   Allow"}else{"Ctrl + Enter   Turn off"},MINT);
            text(s,26,333,570,"Enter keeps the current setting.",SOFT);
        }else{
            text(s,26,94,562,"Inference is off by default. This choice lasts one session.",INK);
            text(s,26,126,562,"If worker status is lost, local requests stop.",SOFT);
            text(s,26,166,570,&format!("Worker status   /   {:?}",self.reason),SOFT);
            let ready=self.reason==Health::Ready;
            band(s,26,218,448,58,if ready{SELECT}else{PANEL});
            let label=if !ready{"Unavailable   /   Waiting for a healthy worker"}
                else if on{"Enter    Review turning off local inference"}else{"Enter    Review allowing local inference"};
            text(s,44,243,398,label,if ready{MINT}else{AMBER});
            #[cfg(feature = "startup")]
            if on {
                text(s,26,296,578,"Press Alt A to open the Local AI assistant.",MINT);
            }
            let (msg,tone)=match self.verdict {
                Some(Verdict::Denied)=>("Request unavailable. Check Monitor before retrying.",RED),
                Some(Verdict::Kept)=>("Setting unchanged.",SOFT),
                Some(Verdict::Enabled)=>("Local requests allowed for this session.",MINT),
                Some(Verdict::Disabled)=>("Local requests blocked. Previous answers invalidated.",MINT),
                _=>("A separate confirmation is required.",SOFT),
            };
            text(s,26,333,578,msg,tone);
        }
    }
}
