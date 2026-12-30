//! Lifecycle for the standalone, volatile application ownership interval.
#![no_std]
#![forbid(unsafe_code)]
use aios_ps2kbd::{InputEvent,SequencedInput,INPUT_QUEUE_CAPACITY};
use desktop_apps::wm::PixelAllocator;
use work_path::{Drain,Output,Path,Plane,Reason};
use work_runtime::State;

pub type Batch=[SequencedInput;INPUT_QUEUE_CAPACITY];
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum Notice { Ready, Repaint(u64), Question(u64), Armed(u64) }
#[cfg(owner_link)]
pub use work_runtime::answers::link::Classifier;

#[cfg(owner_link)]
#[derive(Debug,Clone,Copy)]
pub struct Epoch { first:u64, hz:u64 }
#[cfg(owner_link)]
impl Epoch {
    pub fn elapsed(self,tick:u64)->Option<u64>{
        Some((tick.checked_sub(self.first)? as u128*1000/self.hz as u128) as u64)
    }
}

pub trait Device:Output{
    /// Obtain the input lane and discard inherited data before the first read.
    fn acquire(&mut self)->bool;
    /// Bounded read. All removals must be reflected in the matching audit.
    fn read(&mut self,out:&mut Batch)->Option<(usize,Drain)>;
    fn tick(&mut self)->u64;
    fn wait(&mut self);
    /// Supply at most one pre-opened, exclusive project store. Failure is
    /// distinct from choosing the original memory session.
    fn project(&mut self)->Result<Option<work_runtime::Project>,Reason>{Ok(None)}
    fn counters(&mut self)->Option<work_shell::gauges::Counters>{None}
    /// Off by default. Installation moves the only endpoint to a trusted
    /// worker. Reports must be bounded samples, never inline inference.
    #[cfg(owner_link)]
    fn wants_reader(&self)->bool{false}
    #[cfg(owner_link)]
    fn install(&mut self,_worker:Classifier,_clock:Epoch)->bool{false}
    #[cfg(owner_link)]
    fn status(&mut self,_now_ms:u64)->Option<[u8;48]>{None}
    fn notify(&mut self,what:Notice);
    /// Also required for a failed acquisition. Never forward residual input.
    fn disarm(&mut self);
}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub struct Report{
    pub outcome:Result<(),Reason>,
    pub cleared:bool,
    pub frames:u64,
    pub delivered:u64,
    pub polls:u64,
    pub refreshes:u64,
}

fn sample(d:&mut impl Device,b:&mut Batch)->Result<(usize,Drain),Reason>{
    let (count,after)=d.read(b).ok_or(Reason::Loss)?;
    if count>b.len(){return Err(Reason::Loss);}
    Ok((count,after))
}

#[inline(never)]
fn drive(d:&mut impl Device,px:&'static dyn PixelAllocator,hz:u64,r:&mut Report)->Result<(),Reason>{
    let original=d.mode();
    if !d.acquire(){return Err(Reason::Loss);}
    let mut buf=[SequencedInput{sequence:0,event:InputEvent::PointerMove{dx:0,dy:0}};INPUT_QUEUE_CAPACITY];
    let (count,initial)=sample(d,&mut buf)?;
    if count!=0{return Err(Reason::Loss);}
    if original!=d.mode(){return Err(Reason::Display);}
    let first=d.tick();
    let project=d.project()?;
    let mut path=Path::mount(initial,px,hz,first,d,project)?;
    r.frames=path.frames();
    // Reject input accumulated while the first screen was still being transferred.
    let (n,seen)=sample(d,&mut buf)?;
    if n!=0 || !seen.neutral{return Err(Reason::Loss);}
    let mut last=d.tick();
    path.poll(last,&[],seen,d)?;
    #[cfg(owner_link)]
    let epoch=Epoch{first,hz};
    #[cfg(owner_link)]
    let installed=if d.wants_reader(){
        let endpoint=path.bind_reader().ok_or(Reason::Loss)?;
        if !d.install(endpoint,epoch){return Err(Reason::Loss);}
        true
    }else{false};
    d.notify(Notice::Ready);
    let mut still=0u32;
    let mut armed=false;
    loop{
        d.wait();
        let now=d.tick();
        if now<last{return Err(Reason::Clock);}
        if now==last{
            still+=1;
            if still>65536{return Err(Reason::Clock);}
        }else{still=0;}
        last=now;
        let (n,after)=sample(d,&mut buf)?;
        r.polls=r.polls.saturating_add(1);
        r.delivered=r.delivered.saturating_add(n as u64);
        #[cfg(owner_link)]
        let state=if installed{
            let ms=epoch.elapsed(now).ok_or(Reason::Clock)?;
            let status=d.status(ms);
            path.poll_observed(now,&buf[..n],after,d,status.as_ref())?
        }else{path.poll(now,&buf[..n],after,d)?};
        #[cfg(not(owner_link))]
        let state=path.poll(now,&buf[..n],after,d)?;
        if state==State::Exited{return Ok(());}
        if path.counter_due(){
            let measured=d.counters();
            if path.measure(measured,d)?{r.refreshes=r.refreshes.saturating_add(1);}
        }
        if path.frames()!=r.frames{
            r.frames=path.frames();
            armed=false;
            d.notify(if state==State::Question{Notice::Question(r.frames)}else{Notice::Repaint(r.frames)});
        }else if !armed && n==0 && after.neutral && state==State::Question {
            armed=true;
            d.notify(Notice::Armed(r.frames));
        }
    }
}

/// The owner of this profile ends in a parked state even on setup failure.
/// Refuse to clear a replacement display on the way out.
#[inline(never)]
pub fn run(d:&mut impl Device,px:&'static dyn PixelAllocator,hz:u64)->Report{
    let mut r=Report{outcome:Err(Reason::Display),cleared:false,frames:0,delivered:0,polls:0,refreshes:0};
    let original=d.mode();
    if let Some(plane)=original.and_then(Plane::bind){
        r.outcome=drive(d,px,hz,&mut r);
        r.cleared=d.mode()==original && (r.outcome.is_ok() || plane.clear(d));
        if !r.cleared{r.outcome=Err(Reason::Display);}
    }
    d.disarm();
    r
}
