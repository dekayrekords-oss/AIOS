#![cfg_attr(not(test), no_std)]
#[cfg(not(test))]
#[path="../../user/m1_rt_ctrl/src/timing.rs"]
pub mod timing;
#[cfg(not(test))]
#[path="../../kernel/src/smp_accounting.rs"]
pub mod accounting;

#[cfg(test)]
mod witness {
    use sensor::accounting::{Cpu,Edge,Fault,Grid,Phase,Sample,Stats,Trace};
    use sensor::timing::PERIOD_NS as PERIOD;
    use groups::thread_group as th;
    use groups::sched_model::cpu_budget::Limit;
    use groups::waitq_model::CompletionEvent;
    const BUDGET:u64=5_000_000;
    const CALLS:u64=20_000_000/64;
    const TICKS:u64=16;
    const LOAD:u64=100_000;
    fn tid(i:usize)->u64 { (57u64<<32) | i as u64 }

    #[derive(Clone,Copy,Debug,Eq,PartialEq)]
    enum FaultAt { Clear, Contended, Backlog, Isr, Slow, Hung }

    // Scheduling coordinates, not measurements. All logical CPUs progress in
    // the same trace. A masked interrupt and a ready task can have the same
    // numerical delay, so observe each edge instead of guessing from averages.
    fn other(c:&mut Cpu,index:usize,base:u64) {
        let t=tid(index);
        c.ready(t,base,base).unwrap();
        c.dispatch(t,base+157).unwrap();
        assert!(c.interrupt(base+200,false).unwrap());
        c.advance(base+750).unwrap();
    }
    fn encounter<const N:usize>(m:&mut Trace<N>, lane:usize, base:u64, f:FaultAt)->Option<Sample> {
        let who=tid(lane+1);
        let helper=tid(N+5);
        match f {
            FaultAt::Contended|FaultAt::Isr|FaultAt::Hung=>{
                let core=&mut m.cpu[lane];
                core.edge(base,Edge::Mask).unwrap();
                if f!=FaultAt::Isr {core.edge(base+20_000,Edge::Block).unwrap();}
                assert!(!core.interrupt(base+30_000,true).unwrap());
                m.compare(lane,base+30_000,Phase::Interrupt,1,0).unwrap();
                if f==FaultAt::Hung {
                    // Keep the unresolved owner and outstanding work visible.
                    m.cpu[lane].advance(base+LOAD).unwrap();
                    return None;
                }
                if f==FaultAt::Contended {m.cpu[lane].edge(base+90_000,Edge::Acquired).unwrap();}
                m.cpu[lane].edge(base+LOAD,Edge::Unmask).unwrap();
                assert!(m.cpu[lane].interrupt(base+LOAD,true).unwrap());
                m.cpu[lane].ready(who,base,base+LOAD).unwrap();
            }
            _=>{
                let c=&mut m.cpu[lane];
                assert!(c.interrupt(base,true).unwrap());
                if f==FaultAt::Backlog { c.ready(helper,base,base).unwrap(); }
                c.ready(who,base,base).unwrap();
                let depth=c.depth() as u64;
                if f==FaultAt::Backlog {
                    m.compare(lane,base,Phase::Enqueue,1,depth).unwrap();
                    m.cpu[lane].dispatch(helper,base+LOAD).unwrap();
                }
            }
        }
        let delay=if matches!(f,FaultAt::Clear|FaultAt::Slow){0}else{LOAD};
        let s=m.cpu[lane].dispatch(who,base+delay+125).unwrap();
        m.compare(lane,s.ran,Phase::Dispatch,125,s.response()).unwrap();
        Some(s)
    }
    fn irq(f:FaultAt)->(Trace<4>,bool) {
        let mut t=Trace::<4>::new(0);
        let mut complete=0;
        for call in 0..CALLS {
            let base=call*200_000;
            for i in 0..4 {
                if i!=2 {other(&mut t.cpu[i],i+1,base);}
            }
            let hit=if call==1640 {f}else{FaultAt::Clear};
            if encounter(&mut t,2,base,hit).is_none(){break}
            complete+=1;
        }
        let stats=t.cpu[2].stats();
        // This mirrors the counter portion only. No real GS, IF or return
        // registers are read. Explicit register control cases appear below.
        let ok=irq_gate(complete,stats.nested_irqs,stats.nested_irqs,true,0);
        (t,ok)
    }
    fn irq_gate(calls:u64,ticks:u64,in_sys:u64,gs_same:bool,open:u64)->bool{
        calls==CALLS && ticks>0 && in_sys>0 && gs_same && open==0
    }
    #[test]
    fn four_core_full_yield_counts_keep_equal_latency_diagnoses_distinct() {
        let (clear,ok)=irq(FaultAt::Clear);assert!(ok && clear.first().is_none());
        let (hold,ok)=irq(FaultAt::Contended);assert!(ok);
        let (backlog,ok)=irq(FaultAt::Backlog);assert!(ok);
        let (isr,ok)=irq(FaultAt::Isr);assert!(ok);
        for machine in [&clear,&hold,&backlog,&isr] {
            for (i,c) in machine.cpu.iter().enumerate(){
                let extra=u64::from(i==2 && machine.cpu[2].stats().max_queue==2);
                assert_eq!(c.stats().dispatches,CALLS+extra);
                assert!(c.quiescent());
            }
        }
        let a=hold.cpu[2].stats(); let b=backlog.cpu[2].stats();
        assert_eq!(a.max_wake_ns,b.max_wake_ns);assert_eq!(a.max_wake_ns,100125);
        assert_eq!((a.irq_off,a.lock_wait,a.both,a.masked_or_blocked()),(100000,70000,70000,100000));
        assert_eq!((b.irq_off,b.lock_wait,b.both,b.max_queue),(0,0,0,2));
        assert_eq!((a.max_ready_ns,b.max_ready_ns),(125,100125));
        assert_eq!(isr.cpu[2].stats().lock_wait,0);
        for (label,m,time,phase) in [("locked",&hold,328030000,Phase::Interrupt),
            ("queued",&backlog,328000000,Phase::Enqueue),("masked",&isr,328030000,Phase::Interrupt)] {
            let d=m.first().unwrap();
            assert_eq!((d.cpu,d.time,d.phase),(2,time,phase));
            let s=m.cpu[2].stats();
            println!("IRQ4 {label} first={} cpu={} phase={:?} masked={} blocked={} both={} depth={} wake={} ready={} yields={}",d.time,d.cpu,d.phase,s.irq_off,s.lock_wait,s.both,s.max_queue,s.max_wake_ns,s.max_ready_ns,CALLS);
        }
    }
    #[test]
    fn unanswered_interrupt_is_not_turned_into_a_pass_by_timeout_extension() {
        let (mut t,ok)=irq(FaultAt::Hung);
        assert!(!ok);
        let d=t.first().unwrap();
        assert_eq!((d.phase,d.time),(Phase::Interrupt,328030000));
        assert_eq!(t.cpu[2].stats().dispatches,1640);
        for n in [1,2,100] {
            let now=328_000_000+n*1_000_000;
            let c=&mut t.cpu[2];assert!(!c.interrupt(now,true).unwrap());
            assert!(c.masked() && c.waiting());
            t.compare(2,now,Phase::Terminate,CALLS,1640).unwrap();
            assert_eq!(t.first(),Some(d));
        }
        for (ticks,nested,same,open) in [(0,1,true,0),(1,0,true,0),(1,1,false,0),(1,1,true,1)] {
            assert!(!irq_gate(CALLS,ticks,nested,same,open));
        }
        assert!(irq_gate(CALLS,1,1,true,0));
        println!("IRQ4 held first=328030000 completed=1640 open=1");
    }

    fn coexist(f:FaultAt,cost:u64)->(Trace<8>,Grid) {
        let mut t=Trace::<8>::new(0);
        let mut grid=Grid::new(PERIOD,TICKS,BUDGET).unwrap();
        for i in 0..TICKS {
            let due=grid.next();
            for lane in 0..8 { if lane!=1 { other(&mut t.cpu[lane],lane+1,due); } }
            let chosen=if i==6 {f} else {FaultAt::Clear};
            let available=due.max(t.cpu[1].now());
            let Some(s)=encounter(&mut t,1,available,chosen) else { break };
            let work=if chosen==FaultAt::Slow {cost} else {900000};
            let publish=s.ran+work;
            t.cpu[1].advance(publish).unwrap();
            t.compare(1,publish,Phase::Publish,900000,work).unwrap();
            grid.observe(due,s.ran,Some(publish)).unwrap();
        }
        (t,grid)
    }
    #[test]
    fn eight_lanes_retained_legacy_success_cannot_certify_the_grid() {
        for (label,f,phase) in [("control",FaultAt::Clear,None),("locked",FaultAt::Contended,Some(Phase::Interrupt)),
                ("queued",FaultAt::Backlog,Some(Phase::Enqueue)),("slow",FaultAt::Slow,Some(Phase::Publish))] {
            let (t,grid)=coexist(f,1_010_000);
            assert_eq!(t.first().map(|d|d.phase),phase);
            assert_eq!(grid.legacy_overruns,0);assert_eq!(grid.published,TICKS);
            assert_eq!(grid.complete(),phase.is_none());
            assert_eq!(grid.first_bad,phase.map(|_|7000000));
            assert_eq!(grid.strict_rejections,u64::from(phase.is_some()));
            for (i,c) in t.cpu.iter().enumerate() {
                assert!(c.quiescent());
                assert_eq!(c.stats().dispatches,TICKS+u64::from(i==1&&f==FaultAt::Backlog));
            }
            let s=t.cpu[1].stats();
            println!("MIX8 {label} first={} due={} masked={} lock={} depth={} ready={} wake={} max={} old={} reject={}",
                t.first().map_or(0,|v|v.time),grid.first_bad.unwrap_or(0),s.irq_off,s.lock_wait,s.max_queue,s.max_ready_ns,s.max_wake_ns,
                grid.totals.max_response_ns,grid.legacy_overruns,grid.strict_rejections);
        }
    }
    #[test]
    fn both_thresholds_and_exact_integer_boundaries() {
        for (delay,cost,legacy,strict) in [
            (0,999999,0,true),(0,1000000,0,false),(0,1000001,0,false),
            (999999,1,0,false),(1000000,1,0,false),(1040000,10000,0,false),
            (0,4999999,0,false),(0,5000000,0,false),(0,5000001,1,false)] {
            let mut g=Grid::new(10*PERIOD,1,BUDGET).unwrap();
            g.observe(10*PERIOD,10*PERIOD+delay,Some(10*PERIOD+delay+cost)).unwrap();
            assert_eq!(g.legacy_overruns,legacy);
            assert_eq!(g.complete(),strict);
            assert_eq!(g.totals.skipped,delay/PERIOD);
            assert_eq!(g.totals.max_response_ns,delay+cost);
            assert_eq!(g.strict_rejections,u64::from(!strict));
        }
        let mut g=Grid::new(PERIOD,2,BUDGET).unwrap();
        g.observe(PERIOD,4*PERIOD,None).unwrap();
        assert_eq!((g.next(),g.totals.skipped,g.totals.waits),(5*PERIOD,3,1));
        g.observe(5*PERIOD,5*PERIOD,Some(5*PERIOD+1)).unwrap();
        assert!(!g.complete());
        assert_eq!((g.samples,g.published,g.strict_rejections,g.first_bad),(2,1,1,Some(PERIOD)));
    }
    #[test]
    fn clock_gaps_short_runs_overlap_and_wrap_do_not_create_releases() {
        assert_eq!(Grid::new(u64::MAX-PERIOD,2,BUDGET),Err(Fault::Overflow));
        assert_eq!(Grid::new(0,0,BUDGET),Err(Fault::Invalid));
        let mut g=Grid::new(PERIOD,2,BUDGET).unwrap();
        for (d,w,p) in [(PERIOD,PERIOD-1,PERIOD),(PERIOD,PERIOD,PERIOD-1),
                        (0,PERIOD,PERIOD),(PERIOD*2,PERIOD*2,PERIOD*2),(PERIOD,u64::MAX,u64::MAX)] {
            let old=g;assert!(g.observe(d,w,Some(p)).is_err());assert_eq!(g,old);
        }
        g.observe(PERIOD,PERIOD,Some(2*PERIOD+5)).unwrap();
        assert!(!g.complete());
        let old=g;
        assert_eq!(g.observe(2*PERIOD,2*PERIOD+3,None),Err(Fault::Clock));
        assert_eq!(g,old);
        g.observe(2*PERIOD,2*PERIOD+6,Some(2*PERIOD+10)).unwrap();
        assert_eq!(g.observe(3*PERIOD,3*PERIOD,None),Err(Fault::Repeat));
        assert!(!g.complete());
    }
    #[test]
    fn phase_oracle_works_without_rounding_or_catch_up() {
        let mut seed=77_u64;
        let mut g=Grid::new(2_000_000,100000,BUDGET).unwrap();
        let mut due=2_000_000;let mut skipped=0;let mut misses=0;
        let mut late=0;let mut max=0;let mut bad=0;let mut available=0;
        for n in 0..100000 {
            seed=seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let wake=available.max(due+(seed>>27)%3900001);
            let last=due+((wake-due)/PERIOD)*PERIOD;
            let publish=wake+(seed%600001);
            let present=n%23!=7;
            available=if present {publish}else{wake};
            if present {
                max=max.max(publish-due);
                if publish>last+PERIOD {late+=1;}
            }else{misses+=1;}
            skipped+=(last-due)/PERIOD;
            if !present || publish>=due+PERIOD {bad+=1;}
            g.observe(due,wake,present.then_some(publish)).unwrap();
            due=last+PERIOD;
            assert_eq!((g.next(),g.totals.skipped,g.totals.waits,g.totals.max_response_ns,g.totals.late_outputs,g.strict_rejections),
                       (due,skipped,misses,max,late,bad));
        }
        println!("SCHED_PHASE cases=100000 waits={misses} skipped={skipped} late={late} strict={bad}");
    }

    #[test]
    fn queue_identity_cancellation_and_backward_clock_are_atomic() {
        let mut c=Cpu::new(0);
        for invalid in [0,1,1<<32,u64::MAX,tid(32)] {
            assert_eq!(c.ready(invalid,1,1),Err(Fault::Invalid));
        }
        for i in 1..32 {c.ready(tid(i),i as u64,100).unwrap();}
        let s=c.stats();
        assert_eq!(c.ready(tid(1)+(1<<32),0,1000),Err(Fault::Busy));
        assert_eq!(c.dispatch(tid(30),1500),Err(Fault::WrongOrder));
        assert_eq!(c.cancel(tid(1),99),Err(Fault::Clock));
        assert_eq!(c.stats(),s);assert_eq!(c.now(),100);
        c.cancel(tid(1),101).unwrap();let new=tid(1)+(1<<32);
        c.ready(new,102,102).unwrap();
        assert_eq!(c.cancel(tid(1),190),Err(Fault::NoTicket));
        for i in 2..32 {assert_eq!(c.dispatch(tid(i),150).unwrap().thread,tid(i));}
        let r=c.dispatch(new,180).unwrap();assert_eq!((r.delivery(),r.ready()),(0,78));
        assert!(c.quiescent());assert_eq!(c.stats().queued_ns,80);
        assert_eq!(c.stats().wakeups,c.stats().dispatches+c.stats().cancelled);
    }

    #[test]
    fn independent_tick_oracle_checks_mask_lock_overlap_and_nesting() {
        let mut c=Cpu::new(0);let mut expected=Stats::default();let mut depth=0;
        let mut busy=false;let mut seed=9307_u64;
        for now in 0..100000 {
            seed=seed.wrapping_mul(1103515245).wrapping_add(12345);
            match seed>>61 {
                0 if depth<8=>{c.edge(now,Edge::Mask).unwrap();depth+=1;}
                1 if depth>0=>{c.edge(now,Edge::Unmask).unwrap();depth-=1;}
                2 if !busy=>{c.edge(now,Edge::Block).unwrap();busy=true;}
                3 if busy=>{c.edge(now,Edge::Acquired).unwrap();busy=false;}
                _=>{}
            }
            expected.elapsed+=1;
            if depth!=0 {expected.irq_off+=1;}
            if busy {expected.lock_wait+=1;}
            if busy && depth!=0 {expected.both+=1;}
            c.advance(now+1).unwrap();assert_eq!(c.stats(),expected);
        }
        let mut sample=Trace::<4>::new(90);
        assert_eq!(sample.cpu[0].edge(91,Edge::Acquired),Err(Fault::Unmatched));
        assert_eq!(sample.cpu[0].edge(91,Edge::Unmask),Err(Fault::Depth));
        assert_eq!(sample.compare(4,105,Phase::Lock,0,1),Err(Fault::Invalid));
        sample.compare(3,100,Phase::Lock,0,1).unwrap();
        assert_eq!(sample.compare(0,97,Phase::Control,0,1),Err(Fault::Clock));
        sample.compare(0,100,Phase::Dispatch,0,1).unwrap();
        assert_eq!(sample.first().unwrap().cpu,3);
    }

    #[derive(Default)]
    struct End(usize);
    impl th::Endpoint for End { fn revoke(&mut self){self.0+=1;} }
    fn new_group()->th::Group<End> {
        let mut g=th::Group::new(End::default(), Limit::new(100,20,0,255).unwrap(),255,2,0).unwrap();
        for (base,access) in [(0x21000,th::Access::Execute),(0x27000,th::Access::Write)] {
            g.map(th::Page {base,frame:base*2,access}).unwrap();
        }
        g
    }
    fn req(control:u64)->th::Spawn {
        th::Spawn{entry:0x21068,arg:0,bytes:0,flags:u64::from(control==0),control,tls:0}
    }
    fn add(g:&mut th::Group<End>)->th::Id {
        let r=g.prepare(g.owner(),req(0x27000)).unwrap();
        g.commit(r,th::Allocation::Mapped).unwrap().id
    }
    #[test]
    fn stale_ticket_never_cancels_the_same_numeric_slot_after_retirement() {
        let mut q=Cpu::new(0);
        for n in 0..120 {
            let mut old=new_group();let leader=old.owner();let t=add(&mut old);
            let run=old.dispatch(t,0,10,10).unwrap();
            let op=old.retain(t).unwrap();let req=old.prepare(leader,req(0)).unwrap();
            let th::Join::Waiting(w)=old.join(leader,t).unwrap() else{panic!()};
            let start=n*10;
            q.ready(leader.raw(),start,start).unwrap();
            old.interrupt(w,CompletionEvent::Cancel).unwrap();
            q.cancel(leader.raw(),start+1).unwrap();
            old.kill();assert!(!old.drained());assert_eq!(old.service().0,1);
            assert_eq!(old.retain(t),Err(th::Error::Sealed));
            let mut order=[0,1,2];
            order.rotate_left(n as usize%3);
            if n%2==1 {order.swap(1,2);}
            for (i,&step) in order.iter().enumerate() {
                match step {
                    0=>{old.release(op).unwrap();}
                    1=>{old.switch_out(run,12,12).unwrap();}
                    _=>{assert_eq!(old.commit(req,th::Allocation::Mapped),Err(th::Error::Sealed));}
                }
                assert_eq!(old.drained(),i==2);
            }
            let mut g=new_group();let parent=g.owner();let child=add(&mut g);
            assert_eq!(leader.raw()as u16,parent.raw()as u16);assert_ne!(leader,parent);
            assert_eq!(t.raw()as u16,child.raw()as u16);assert_ne!(t,child);
            let th::Join::Waiting(k)=g.join(parent,child).unwrap() else{panic!()};
            assert_ne!(k,w);
            assert!(g.interrupt(w,CompletionEvent::Timeout).is_err());
            assert!(g.switch_out(run,20,20).is_err());assert!(g.release(op).is_err());
            assert!(g.commit(req,th::Allocation::Mapped).is_err());
            g.exit(child,-42).unwrap();
            assert_eq!(g.counts().wakes,1);
            q.ready(parent.raw(),start+2,start+2).unwrap();
            assert_eq!(q.cancel(leader.raw(),start+3),Err(Fault::NoTicket));
            assert!(q.dispatch(leader.raw(),start+3).is_err());
            q.dispatch(parent.raw(),start+4).unwrap();
            assert_eq!(g.join(parent,child),Ok(th::Join::Ready(-42)));
            assert_eq!(g.join(parent,child),Err(th::Error::Gone));
            assert_eq!(g.pending(),0);
            g.kill();assert!(g.drained());
        }
        assert_eq!((q.stats().dispatches,q.stats().cancelled),(120,120));
        println!("REVOKE generations=120 drain_orders=6 stale_accepted=0");
    }
    #[test]
    fn per_cpu_contention_is_distinct_from_control_demand() {
        let mut t=Trace::<8>::new(0);
        for i in 0..8 {
            let c=&mut t.cpu[i];
            c.ready(tid(i+1),100,150).unwrap();
            if i==0 {
                c.edge(160,Edge::Mask).unwrap();
                c.edge(170,Edge::Block).unwrap();
                c.edge(4_999_900,Edge::Acquired).unwrap();
                c.edge(5_000_000,Edge::Unmask).unwrap();
            }
            c.dispatch(tid(i+1),if i==0 {5_000_200} else {200}).unwrap();
        }
        assert_eq!(t.cpu[0].stats().max_wake_ns,5_000_100);
        for c in &t.cpu[1..] {
            assert_eq!(c.stats().max_wake_ns,100);
            assert_eq!(c.stats().masked_or_blocked(),0);
        }
    }
}
