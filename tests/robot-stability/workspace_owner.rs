use aios_ps2kbd::{Decoder,InputEvent,InputConsumer,InputQueue};
use desktop_apps::wm::HEAP_PIXELS;
use work_path::{Mode,Format,Output,Drain,Feed,Reason};
use work_owner::{run,Batch,Device,Notice};
use work_runtime::Stop;
use work_shell::{W,H};
use std::collections::VecDeque;

#[derive(Clone,Copy)]
enum Poll{Empty,Bytes(&'static [u8]),Loss,Pending,Missing,Excess}
use Poll::*;

const NOTES:Poll=Bytes(&[56,3,131,184]);
const QUIT:Poll=Bytes(&[29,16,144,157]);
const OK:Poll=Bytes(&[29,28,156,157]);
const MASK:u64=1_000_000;
struct Probe{
    m:Mode,
    q:InputQueue,
    scans:Decoder,
    steps:VecDeque<Poll>,
    history:Vec<Notice>,
    grant:bool,starts:usize,ends:usize,attempts:usize,
    paint:usize,short:usize,change:usize,filled:Vec<bool>,
    now:u64,back:bool,freeze:bool,
}
impl Probe{
    fn new(v:&[Poll])->Self{
        Self{
            m:Mode{width:W,height:H,stride:W,bytes:W*H*4,identity:0x2000,format:Format::Bgr},
            q:InputQueue::new(),scans:Decoder::new(),
            steps:[Empty,Empty].into_iter().chain(v.iter().copied()).collect(),
            history:vec![],grant:true,starts:0,ends:0,attempts:0,paint:0,short:0,
            change:0,filled:vec![true;H],now:5000,back:false,freeze:false,
        }
    }
    fn clean(&self)->bool{self.filled.iter().all(|b|!*b)}
    fn once(&self){assert_eq!((self.starts,self.ends),(1,1));}
}
impl Output for Probe{
    fn mode(&self)->Option<Mode>{Some(self.m)}
    fn write(&mut self,m:Mode,x:usize,y:usize,w:&[u32])->usize{
        assert_eq!(m,self.m);assert_eq!((x,w.len()),(0,W));assert_eq!(self.ends,0);
        self.paint+=1;
        self.filled[y]=w.iter().any(|v|*v!=0);
        if self.paint==self.change{self.m.identity+=4;}
        if self.paint==self.short{0}else{W}
    }
}
impl Device for Probe{
    fn acquire(&mut self)->bool{self.starts+=1;self.grant}
    fn disarm(&mut self){self.ends+=1;}
    fn read(&mut self,out:&mut Batch)->Option<(usize,Drain)>{
        self.attempts+=1;
        let poll=self.steps.pop_front().unwrap_or(if self.freeze{Empty}else{Missing});
        let mut feed=Feed::default();
        match poll{
            Bytes(bytes)=>for &b in bytes{
                if let Some(e)=self.scans.push(b){self.q.push(InputEvent::Key(e));}
            },
            Missing=>return None,
            Loss=>feed.auxiliary_lost+=1,
            _=>{}
        }
        let mut n=0;
        while let Some(e)=self.q.pop_for(InputConsumer::Desktop){out[n]=e;n+=1;}
        if matches!(poll,Excess){n=out.len()+1;}
        Some((n,Drain{feed,neutral:!matches!(poll,Pending),audit:self.q.audit()}))
    }
    fn tick(&mut self)->u64{if self.back{self.now-=1;}else if !self.freeze{self.now+=1000;}self.now}
    fn wait(&mut self){}
    fn notify(&mut self,v:Notice){assert!(!self.clean());self.history.push(v);}
}
#[test]
fn full_order_and_terminal_drain(){
    let mut d=Probe::new(&[NOTES,Bytes(&[30,158]),QUIT,Pending,OK,Empty,OK,NOTES]);
    let r=run(&mut d,&HEAP_PIXELS,MASK);
    assert_eq!(r.outcome,Ok(()));assert!(d.clean() && r.cleared);
    assert_eq!(r.polls,7);assert!(r.delivered>0 && r.frames>=4);
    d.once();assert_eq!(d.steps.len(),1);
    assert_eq!(d.history[0],Notice::Ready);
    assert!(matches!(d.history.last(),Some(Notice::Armed(n))if *n==r.frames));
    assert!(d.history.iter().filter(|x|matches!(x,Notice::Question(_))).count()>=1);
    assert_eq!(d.history.iter().filter(|x|matches!(x,Notice::Armed(_))).count(),1);
    println!("WORK_OWNER exits=1 held_accept_refused=1 after_exit_unread=1 cleared=1");
}
#[test]
fn no_unrendered_input(){
    for (step,event) in [(0,NOTES),(1,QUIT),(0,Pending),(1,Pending),(1,Loss),(1,Excess),(0,Missing)]{
        let mut d=Probe::new(&[NOTES]);d.steps[step]=event;
        let result=run(&mut d,&HEAP_PIXELS,MASK);
        assert_eq!(result.outcome,Err(Reason::Loss));assert!(result.cleared && d.clean());
        d.once();assert!(d.history.is_empty());assert_eq!(d.attempts,step+1);
    }
}
#[test]
fn bounded_reads_and_claims(){
    let mut d=Probe::new(&[]);d.grant=false;
    assert_eq!(run(&mut d,&HEAP_PIXELS,MASK).outcome,Err(Reason::Loss));
    d.once();assert_eq!(d.attempts,0);
    let mut d=Probe::new(&[]);d.m.identity=0;
    let r=run(&mut d,&HEAP_PIXELS,MASK);
    assert_eq!(r.outcome,Err(Reason::Display));assert!(!r.cleared);
    assert_eq!((d.starts,d.ends,d.paint),(0,1,0));
    for fault in [Excess,Missing,Loss]{
        let mut d=Probe::new(&[NOTES,QUIT,fault,Empty,OK]);
        let r=run(&mut d,&HEAP_PIXELS,MASK);
        assert_eq!(r.outcome,Err(Reason::Loss));assert!(r.cleared && d.clean());
        d.once();assert_eq!(d.steps.len(),2);
    }
}
#[test]
fn failure_during_repaint(){
    let mut d=Probe::new(&[NOTES,QUIT]);d.short=2*H+12;
    let r=run(&mut d,&HEAP_PIXELS,MASK);d.once();
    assert_eq!(r.outcome,Err(Reason::Session(Stop::Transfer)));assert!(r.cleared&&d.clean());
    assert_eq!(d.steps.len(),1);assert_eq!(d.history,[Notice::Ready]);
    let mut d=Probe::new(&[NOTES,QUIT]);d.change=2*H+91;
    let r=run(&mut d,&HEAP_PIXELS,MASK);d.once();
    assert_eq!(r.outcome,Err(Reason::Display));assert!(!r.cleared);
    assert_eq!(d.paint,d.change);
}
#[test]
fn no_work_after_clock_fault(){
    let mut d=Probe::new(&[NOTES]);d.back=true;
    let r=run(&mut d,&HEAP_PIXELS,MASK);d.once();
    assert_eq!(r.outcome,Err(Reason::Clock));assert!(d.history.is_empty() && d.clean());
    let mut d=Probe::new(&[Empty]);d.freeze=true;
    let r=run(&mut d,&HEAP_PIXELS,MASK);d.once();
    assert_eq!(r.outcome,Err(Reason::Clock));assert_eq!(r.polls,65536);
    assert_eq!(d.history,[Notice::Ready]);assert!(r.cleared && d.clean());
}
