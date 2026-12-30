//! Fixed-size per-CPU recorder. Units are monotonic nanoseconds. The caller
//! must serialize each CPU. Recording never reads a device or allocates.
//! A rejected observation leaves the complete prior state intact.
use groups::sched_model::{RunQueue, MAX_THREADS};
use crate::timing::{Release, Totals, PERIOD_NS};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Fault { Clock, Depth, Invalid, Busy, NoTicket, Unmatched, WrongOrder, Missing, Repeat, Overflow }
type Checked<T> = Result<T,Fault>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Edge { Mask, Unmask, Block, Acquired }

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Ready { thread:u64, enqueued:u64, scheduled:u64 }

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Stats {
    pub elapsed:u64, pub irq_off:u64, pub lock_wait:u64, pub both:u64,
    pub queued_ns:u64, pub max_ready_ns:u64, pub max_wake_ns:u64,
    pub max_queue:usize, pub wakeups:u64, pub dispatches:u64, pub cancelled:u64,
    pub nested_irqs:u64, pub deferred_irqs:u64,
}
impl Stats {
    pub fn masked_or_blocked(&self) -> u64 { self.irq_off - self.both + self.lock_wait }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Sample {
    pub thread:u64, pub due:u64, pub queued:u64, pub ran:u64, pub depth:usize,
}
impl Sample {
    pub fn delivery(self)->u64 { self.queued-self.due }
    pub fn ready(self)->u64 { self.ran-self.queued }
    pub fn response(self)->u64 { self.ran-self.due }
}

pub struct Cpu {
    last:u64,
    depth:u16,
    waiting:bool,
    ready:[Option<Ready>;MAX_THREADS],
    run:RunQueue,
    stats:Stats,
}
fn slot(thread:u64)->Checked<usize> {
    let tid=(thread as u32) as usize;
    if thread>>32==0 || tid==0 || tid>=MAX_THREADS { return Err(Fault::Invalid); }
    Ok(tid)
}
impl Cpu {
    pub fn new(epoch:u64)->Self {
        Self{ last:epoch,depth:0,waiting:false,ready:[None;MAX_THREADS],
              run:RunQueue::new(),stats:Stats::default() }
    }
    pub fn stats(&self) -> Stats { self.stats }
    pub fn now(&self)->u64 { self.last }
    pub fn depth(&self)->usize { self.run.len() }
    pub fn waiting(&self)->bool { self.waiting }
    pub fn masked(&self)->bool { self.depth>0 }
    pub fn quiescent(&self)->bool { self.run.is_empty() && !self.masked() && !self.waiting }
    fn clock(&mut self, now:u64)->Checked<()> {
        let dt=now.checked_sub(self.last).ok_or(Fault::Clock)?;
        // Wall duration with at least one runnable thread, not queue length
        // multiplied by ticks. Overlapping waits are counted exactly once.
        self.stats.elapsed+=dt;
        if self.masked(){self.stats.irq_off+=dt;}
        if self.waiting{self.stats.lock_wait+=dt;}
        if self.masked() && self.waiting{self.stats.both+=dt;}
        if !self.run.is_empty(){self.stats.queued_ns+=dt;}
        self.last=now;
        Ok(())
    }
    pub fn advance(&mut self, now:u64)->Checked<()> {self.clock(now)}
    pub fn edge(&mut self, now:u64, kind:Edge)->Checked<()> {
        let (d,b)=match kind {
            Edge::Mask=>(self.depth.checked_add(1).ok_or(Fault::Depth)?,self.waiting),
            Edge::Unmask=>(self.depth.checked_sub(1).ok_or(Fault::Depth)?,self.waiting),
            Edge::Block if !self.waiting=>(self.depth,true),
            Edge::Acquired if self.waiting=>(self.depth,false),
            _=>return Err(Fault::Unmatched),
        };
        self.clock(now)?;
        self.depth=d; self.waiting=b;
        Ok(())
    }
    pub fn interrupt(&mut self, now:u64, syscall:bool)->Checked<bool> {
        self.clock(now)?;
        if self.masked() {
            self.stats.deferred_irqs=self.stats.deferred_irqs.saturating_add(1);
            Ok(false)
        }else{
            if syscall {self.stats.nested_irqs=self.stats.nested_irqs.saturating_add(1);}
            Ok(true)
        }
    }
    pub fn ready(&mut self, thread:u64, due:u64, now:u64)->Checked<()> {
        let i=slot(thread)?;
        if now<due {return Err(Fault::Clock);}
        if self.ready[i].is_some()||self.run.is_full(){return Err(Fault::Busy);}
        self.clock(now)?;
        assert!(self.run.push(i as u16));
        self.ready[i]=Some(Ready{thread,scheduled:due,enqueued:now});
        self.stats.max_queue=self.stats.max_queue.max(self.run.len());
        self.stats.wakeups=self.stats.wakeups.saturating_add(1);
        Ok(())
    }
    fn match_ready(&self, thread:u64)->Checked<(usize,Ready)> {
        let i=slot(thread)?;
        let entry=self.ready[i].filter(|e|e.thread==thread).ok_or(Fault::NoTicket)?;
        Ok((i,entry))
    }
    pub fn cancel(&mut self, thread:u64, now:u64)->Checked<()> {
        let (i,_)=self.match_ready(thread)?;
        self.clock(now)?;
        assert_eq!(self.run.remove(i as u16),1);
        self.ready[i]=None;
        self.stats.cancelled=self.stats.cancelled.saturating_add(1);
        Ok(())
    }
    /// Observe one FIFO class of one CPU. A different class is a separate
    /// stream, and may have consumed the time between two observations.
    pub fn dispatch(&mut self, thread:u64, now:u64)->Checked<Sample>{
        let (i,r)=self.match_ready(thread)?;
        if self.run.peek()!=Some(i as u16){return Err(Fault::WrongOrder);}
        self.clock(now)?;
        let event=Sample{thread,due:r.scheduled,queued:r.enqueued,ran:now,depth:self.run.len()};
        assert_eq!(self.run.pop(),Some(i as u16));
        self.ready[i]=None;
        self.stats.max_ready_ns=self.stats.max_ready_ns.max(event.ready());
        self.stats.max_wake_ns=self.stats.max_wake_ns.max(event.response());
        self.stats.dispatches=self.stats.dispatches.saturating_add(1);
        Ok(event)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase { Interrupt, Lock, Enqueue, Dispatch, Control, Publish, Terminate }
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Difference {
    pub time:u64, pub cpu:usize, pub phase:Phase, pub expected:u64, pub observed:u64,
}
pub struct Trace<const N:usize> {
    pub cpu:[Cpu;N],
    first:Option<Difference>,
    last:Option<u64>,
}
impl<const N:usize> Trace<N> {
    pub fn new(epoch:u64)->Self {
        Self{cpu:core::array::from_fn(|_|Cpu::new(epoch)),first:None,last:Some(epoch)}
    }
    /// Compare merged, timestamp-ordered checkpoints. Reject out-of-order
    /// input instead of overwriting the earliest discrepancy.
    pub fn compare(&mut self, cpu:usize, time:u64, phase:Phase, expected:u64, observed:u64)->Checked<()>{
        if cpu>=N {return Err(Fault::Invalid);}
        if self.last.is_some_and(|t|t>time){return Err(Fault::Clock);}
        self.last=Some(time);
        if expected!=observed && self.first.is_none(){
            self.first=Some(Difference{time,cpu,phase,expected,observed});
        }
        Ok(())
    }
    pub fn first(&self)->Option<Difference>{self.first}
}

#[derive(Clone,Copy,Debug,Eq,PartialEq)]
pub struct Grid {
    pub totals:Totals,
    next:u64, previous:u64, expected:u64, work_limit:u64,
    pub samples:u64, pub published:u64, pub legacy_overruns:u64,
    pub strict_rejections:u64, pub first_bad:Option<u64>,
}

impl Grid {
    pub fn new(first:u64,expected:u64,work_limit:u64)->Checked<Self>{
        if expected==0 || work_limit==0 {return Err(Fault::Invalid);}
        first.checked_add(expected.checked_mul(PERIOD_NS).ok_or(Fault::Overflow)?).ok_or(Fault::Overflow)?;
        Ok(Self{totals:Totals::default(),next:first,previous:first,expected,work_limit,
                samples:0,published:0,legacy_overruns:0,strict_rejections:0,first_bad:None})
    }
    pub fn next(&self)->u64 {self.next}
    pub fn observe(&mut self, due:u64, wake:u64, published:Option<u64>)->Checked<()> {
        if self.samples==self.expected {return Err(Fault::Repeat);}
        if self.next!=due {return Err(Fault::Missing);}
        if wake<self.previous || wake<due || published.is_some_and(|p|p<wake) {
            return Err(Fault::Clock);
        }
        let r=Release::at(due,wake).ok_or(Fault::Overflow)?;
        let mut g=*self;
        g.totals.record(r,published).ok_or(Fault::Overflow)?;
        g.next=r.next_ns;
        g.previous=published.unwrap_or(wake);
        g.samples+=1;
        if let Some(p)=published {
            g.published+=1;
            g.legacy_overruns+=u64::from(p-wake > g.work_limit);
        }
        // Qualification asks whether the original release had an output
        // strictly before its boundary. The old 5 ms functional work limit
        // and its strictly-greater-than counter remain visible separately.
        if r.skipped!=0 || published.is_none_or(|p|p-due>=PERIOD_NS) {
            g.strict_rejections+=1;
            g.first_bad.get_or_insert(due);
        }
        *self=g;
        Ok(())
    }
    pub fn complete(self)->bool {
        self.samples==self.expected && self.published==self.samples &&
        self.strict_rejections==0 && self.legacy_overruns==0 &&
        self.totals.skipped==0 && self.totals.waits==0 && self.totals.late_outputs==0
    }
}
