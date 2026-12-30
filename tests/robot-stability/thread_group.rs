#![cfg_attr(not(test), no_std)]

#[cfg(not(test))]
#[path = "../../kernel/src/sched_model.rs"]
pub mod sched_model;
#[cfg(not(test))]
#[path = "../../kernel/src/thread_model.rs"]
pub mod thread_model;
#[cfg(not(test))]
#[path = "../../kernel/src/waitq_model.rs"]
pub mod waitq_model;
#[cfg(not(test))]
#[path = "../../kernel/src/thread_group.rs"]
pub mod thread_group;

#[cfg(test)]
mod traces {
    use groups::sched_model::cpu_budget::Limit;
    use groups::thread_group::*;
    use groups::waitq_model::CompletionEvent::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Debug,Default)]
    struct Close(u32);
    impl Endpoint for Close {
        fn revoke(&mut self) { self.0+=1; assert_eq!(self.0,1); }
    }
    type Lab=Group<Close>;
    const TEXT: u64=0x21_000;
    const DATA: u64=0x41_000;
    const LOCAL: u64=0x63_000;
    fn fresh<E:Endpoint>(end:E) -> Group<E> {
        let mut g=Group::new(end,Limit::new(100,10,7,15).unwrap(),15,4,0).unwrap();
        for (base,access) in [(TEXT,Access::Execute),(DATA,Access::Write),(LOCAL,Access::Read)] {
            g.map(Page {base,frame:base*3,access}).unwrap();
        }
        g
    }
    fn group()->Lab { fresh(Close::default()) }
    fn req(addr:u64)->Spawn {
        Spawn { entry:TEXT+55,arg:u64::MAX,bytes:0,flags:u64::from(addr==0),
                control:addr,tls:LOCAL+33 }
    }
    fn add<E:Endpoint>(g:&mut Group<E>,addr:u64)->Id {
        let r=g.prepare(g.owner(),req(addr)).unwrap();
        g.commit(r,Allocation::Mapped).unwrap().id
    }
    fn wait<E:Endpoint>(g:&mut Group<E>,a:Id,b:Id)->Park {
        match g.join(a,b).unwrap(){ Join::Waiting(k)=>k, _=>panic!("expected wait") }
    }
    #[test]
    fn calls_use_the_exact_abi_and_only_caller_registers() {
        let mut g=group();
        let p=g.owner();
        assert_eq!(g.request(p,45,[0;6]),Ok(Effect::Return(p.raw())));
        assert_eq!(g.request(p,47,[0;6]),Err(Error::Invalid));
        let r=match g.request(p,43,[TEXT,0x1234,4097,0,DATA,LOCAL]).unwrap(){
            Effect::Allocate(r)=>r,_=>panic!("spawn returned early"),
        };
        let s=g.commit(r,Allocation::Mapped).unwrap();
        assert_eq!((s.entry,s.arg,s.pages,s.tls,s.ordinary_mask,s.is_rt),(TEXT,0x1234,2,LOCAL,3,false));
        let t=s.id;
        assert_ne!(t,p);
        assert_eq!(g.request(t,45,[p.raw();6]),Ok(Effect::Return(t.raw())));
        g.request(p,46,[DATA+5,0,0,0,0,0]).unwrap();
        assert_eq!(g.registers(t).unwrap().tls,LOCAL);
        g.request(t,46,[0;6]).unwrap();
        assert_eq!(g.registers(p).unwrap().tls,DATA+5);
        assert_eq!(g.registers(t).unwrap().tls,0);
        let active=g.record(p,t).unwrap();
        assert_eq!(active[..16],[0;16]);
        assert_eq!(active[16..24],t.raw().to_le_bytes());
        assert_eq!(active[24..],s.sp.to_le_bytes());
        assert_eq!(g.request(t,44,[(-57_i64)as u64;6]),Ok(Effect::Terminate));
        assert_eq!(g.request(t,45,[0;6]),Err(Error::Gone));
        let exited=g.record(p,t).unwrap();
        assert_eq!(exited[..8],1u64.to_le_bytes());
        assert_eq!(exited[8..16],(-57_i64).to_le_bytes());
        assert_eq!(exited[16..],active[16..]);
        assert_eq!(g.join(p,t),Ok(Join::Ready(-57)));
        assert_eq!(g.record(p,t),Err(Error::Gone));
    }
    #[test]
    fn reject_forged_ids_tls_control_alias_and_unknown_flags() {
        let mut a=group();
        let mut b=group();
        let p=a.owner(); let q=b.owner();
        for fake in [0, 1, u64::MAX, p.raw()|65536, p.raw()^32, q.raw(), q.raw()|0x1000] {
            assert!(a.identify(fake).is_err());
        }
        assert_eq!(a.identify(p.raw()),Ok(p));
        b.map(Page{base:0x81000,frame:0x500000,access:Access::Read}).unwrap();
        for v in [0x81000, 0xffff, 0x7fff_ffff_ffff,0xffff_8000_0000_0000,u64::MAX] {
            assert!(a.set_tls(p,v).is_err());
        }
        assert!(b.set_tls(p,LOCAL).is_err());
        assert_eq!(a.registers(p).unwrap().tls,0);
        assert!(a.map(Page{base:DATA+4096,frame:TEXT*3,access:Access::Write}).is_err());
        assert!(a.map(Page{base:DATA,frame:0x600000,access:Access::Read}).is_err());
        assert!(a.map(Page{base:0x7fff_feff_f000,frame:0x600000,access:Access::Read}).is_err());
        let v=req(DATA);
        for bad in [Spawn{entry:LOCAL,..v},Spawn{entry:0,..v},Spawn{entry:u64::MAX,..v},
                    Spawn{bytes:255*4096+1,..v},Spawn{bytes:u64::MAX,..v},
                    Spawn{flags:1,..v},Spawn{flags:2,..v},Spawn{flags:1<<63,..v},
                    Spawn{tls:0x81000,..v},Spawn{control:0,..v},Spawn{control:LOCAL,..v},
                    Spawn{control:DATA+4096-16,..v},Spawn{control:DATA+1,..v}] {
            assert!(a.prepare(p,bad).is_err());
        }
        assert_eq!(a.occupied(),1);
        let child=add(&mut a,DATA+4096-32);
        assert_eq!(a.prepare(p,req(DATA+4096-32)),Err(Error::Busy));
        assert!(b.join(q,child).is_err());
        assert!(b.exit(child,0).is_err());
        assert_eq!(a.status(p,child),Ok(None));
    }

    #[test]
    fn stack_matrix_saturates_without_reusing_a_held_page() {
        let mut g=group(); let p=g.owner();
        let mut ranges=Vec::new();
        for (i,(bytes,pages)) in [(0,16),(1,1),(4096,1),(4097,2),(255*4096,255),(32*4096,32),(253*4096+1,254)].into_iter().enumerate() {
            let r=g.prepare(p,Spawn{bytes,..req(DATA+i as u64*32)}).unwrap();
            let s=g.commit(r,Allocation::Mapped).unwrap();
            assert_eq!(s.pages,pages);
            assert_eq!(s.sp%4096,0);
            let guard=s.sp-(pages+1)*4096;
            for &(lo,hi) in &ranges { assert!(s.sp<=lo || guard>=hi); }
            ranges.push((guard,s.sp));
        }
        assert_eq!(g.occupied(),8);
        assert_eq!(g.prepare(p,req(0)),Err(Error::Full));
        g.kill();assert!(g.drained());
    }

    #[test]
    fn rollback_and_seal_at_every_spawn_cut() {
        for fault in [Allocation::NoFrame,Allocation::NoPin,Allocation::MapFailed,Allocation::Mapped] {
            let mut g=group(); let p=g.owner();
            let a=g.prepare(p,req(DATA)).unwrap();
            assert_eq!(g.prepare(p,req(DATA)),Err(Error::Busy));
            if fault!=Allocation::Mapped {
                assert_eq!(g.commit(a,fault),Err(Error::Resources));
                assert_eq!(g.occupied(),1);
                assert_eq!(g.commit(a,Allocation::Mapped),Err(Error::Gone));
                add(&mut g,DATA);
            }
            g.kill();assert_eq!(g.service().0,1);
            if fault==Allocation::Mapped {
                assert!(!g.drained());
                assert_eq!(g.commit(a,fault),Err(Error::Sealed));
            }
            assert!(g.drained());
            let mut h=group(); let parent=h.owner();
            let other=add(&mut h,0);
            let b=h.prepare(parent,req(DATA)).unwrap();
            h.exit(parent,0).unwrap();
            assert_eq!(h.commit(b,fault),Err(Error::Gone));
            assert_eq!(h.occupied(),1);
            assert!(!h.sealed()); h.exit(other,0).unwrap(); assert!(h.drained());
        }
    }

    #[test]
    fn parent_and_children_share_debit_even_when_slots_churn() {
        let mut g=group(); let p=g.owner(); let other=add(&mut g,0);
        assert_eq!(g.dispatch(p,2,0,0),Err(Error::NoCpu));
        assert_eq!(g.dispatch(other,usize::MAX,0,0),Err(Error::NoCpu));
        let first=g.dispatch(p,0,500,0).unwrap();
        assert_eq!(g.dispatch(other,1,501,1),Err(Error::Busy));
        g.switch_out(first,503,3).unwrap();
        assert_eq!(g.remaining(3),7);
        let token=g.dispatch(other,1,900,3).unwrap();
        assert_eq!(g.switch_out(first,920,4),Err(Error::Gone));
        g.exit(other,5).unwrap();
        assert_eq!(g.occupied(),2);
        g.switch_out(token,907,10).unwrap();
        assert_eq!(g.occupied(),1);
        let next=add(&mut g,0);
        assert_eq!(g.dispatch(next,0,999,99),Err(Error::Busy));
        assert_eq!(g.usage().charged,10);
        assert_eq!(g.remaining(100),10);
        let token=g.dispatch(next,0,999,100).unwrap();
        assert_eq!(g.switch_out(token,998,102),Err(Error::Clock));
        g.switch_out(token,1013,114).unwrap();
        assert_eq!(g.remaining(200),6);
        assert_eq!(g.usage().charged,24);
        assert!(matches!(Lab::new(Close::default(),Limit::new(10,3,0,15).unwrap(),4,4,0),Err(Error::NoCpu)));
        for affinity in 0..16 {
            for rt in 0..16 {
                let result=Lab::new(Close::default(),Limit::new(10,3,7,15).unwrap(),affinity,rt,0);
                let want=affinity & !rt & 7;
                if want==0 { assert!(matches!(result,Err(Error::NoCpu))); }
                else { let x=result.unwrap();assert_eq!(x.registers(x.owner()).unwrap().ordinary_mask,want); }
            }
        }
    }

    #[test]
    fn wait_cycles_competing_joiners_and_dead_waiter_unwind() {
        let mut g=group(); let p=g.owner();
        let a=add(&mut g,DATA); let b=add(&mut g,DATA+32); let c=add(&mut g,DATA+64);
        assert_eq!(g.join(p,p),Err(Error::WouldCycle));
        assert_eq!(g.join(a,p),Err(Error::Detached));
        let first=wait(&mut g,a,b);
        let last=wait(&mut g,b,c);
        assert_eq!(g.join(c,a),Err(Error::WouldCycle));
        assert_eq!(g.join(p,c),Err(Error::Busy));
        assert_eq!(g.pending(),2);
        g.exit(b,12).unwrap();
        assert_eq!(g.interrupt(first,Timeout),Err(Error::Gone));
        assert_eq!(g.interrupt(last,Cancel),Err(Error::Gone));
        assert_eq!(g.counts().wakes,1);
        assert_eq!(g.counts().cancels,1);
        assert_eq!(g.pending(),0);
        assert_eq!(g.join(p,b),Err(Error::Busy));
        g.exit(a,13).unwrap();
        assert_eq!(g.join(p,b),Ok(Join::Ready(12)));
        assert_eq!(g.join(p,a),Ok(Join::Ready(13)));
        assert_eq!(g.join(p,b),Err(Error::Gone));
        let k=wait(&mut g,p,c);
        assert_eq!(g.interrupt(k,Wake),Err(Error::Invalid));
        assert_eq!(g.interrupt(k,Kill),Err(Error::Invalid));
        assert_eq!(g.pending(),1);
        g.kill(); assert!(g.drained());assert_eq!(g.counts().cancels,2);
    }

    #[test]
    fn cancellation_retry_and_old_wake_against_reused_ids() {
        let mut g=group();let p=g.owner();
        for n in 0..4096 {
            let t=add(&mut g,DATA);
            let k=wait(&mut g,p,t);
            g.interrupt(k,if n%2==0 {Timeout} else {Cancel}).unwrap();
            let current=wait(&mut g,p,t);
            assert_eq!(g.interrupt(k,Cancel),Err(Error::Gone));
            assert_eq!(g.pending(),1);
            g.exit(t,-n).unwrap();
            assert_eq!(g.interrupt(current,Timeout),Err(Error::Gone));
            assert_eq!(g.exit(t,0),Err(Error::Gone));
            assert_eq!(g.join(p,t),Ok(Join::Ready(-n)));
            let again=add(&mut g,DATA);
            assert_ne!(t,again);
            assert_eq!(t.raw()as u16,again.raw()as u16);
            assert_eq!(g.identify(t.raw()),Err(Error::Gone));
            assert!(g.exit(t,900).is_err());
            assert_eq!(g.status(p,again),Ok(None));
            g.exit(again,n).unwrap();
            assert_eq!(g.join(p,again),Ok(Join::Ready(n)));
        }
        assert_eq!(g.counts(),Counts{publications:8192,wakes:4096,cancels:2048,
            timeouts:2048,releases:0,consumed:8192});
        println!("THREAD_CHURN cycles=4096 published=8192 wakes=4096 consumed=8192");
    }
    #[test]
    fn operation_and_dispatch_tokens_are_one_shot_under_process_seal() {
        for order in 0..6 {
            let mut g=group();let p=g.owner();
            let detached=add(&mut g,0);
            let held=g.retain(detached).unwrap();
            assert_eq!(g.retain(detached),Err(Error::InFlight));
            let run=g.dispatch(detached,1,0,0).unwrap();
            let prep=g.prepare(p,req(DATA)).unwrap();
            g.kill();
            assert!(g.sealed());assert!(!g.drained());
            assert_eq!(g.prepare(p,req(0)),Err(Error::Sealed));
            let mut ack=[0usize,1,2]; ack.rotate_left(order%3);
            if order>2 {ack.swap(0,1);}
            for (i,step) in ack.into_iter().enumerate() {
                assert!(!g.drained());
                match step {
                    0=>{g.release(held).unwrap();assert_eq!(g.release(held),Err(Error::Gone));}
                    1=>{g.switch_out(run,3,3).unwrap();assert_eq!(g.switch_out(run,3,3),Err(Error::Gone));}
                    _=>{assert_eq!(g.commit(prep,Allocation::Mapped),Err(Error::Sealed));}
                }
                assert_eq!(g.drained(),i==2);
            }
            assert_eq!(g.usage().charged,3);
            assert_eq!(g.counts().releases,1);
            assert_eq!(g.service().0,1);
        }
    }
    #[test]
    fn joining_cannot_reclaim_before_last_reference() {
        let mut g=group();let p=g.owner();let child=add(&mut g,DATA);
        let a=g.retain(child).unwrap();g.release(a).unwrap();
        let b=g.retain(child).unwrap();assert_eq!(g.release(a),Err(Error::Gone));
        wait(&mut g,p,child);
        g.exit(child,i64::MIN).unwrap();
        assert_eq!(g.status(p,child),Ok(Some(i64::MIN)));
        assert_eq!(g.join(p,child),Err(Error::InFlight));
        assert_eq!(g.prepare(p,req(DATA)),Err(Error::Busy));
        g.release(b).unwrap();
        assert_eq!(g.join(p,child),Ok(Join::Ready(i64::MIN)));
        let new=add(&mut g,DATA);
        let fresh=g.retain(new).unwrap(); assert_eq!(g.release(b),Err(Error::Gone));
        g.release(fresh).unwrap();
        assert_eq!(g.counts().releases,3);
    }

    fn permute(values:&mut [u8],at:usize,check:&mut impl FnMut(&[u8])) {
        if at==values.len() {check(values);return}
        for i in at..values.len() {
            values.swap(i,at);permute(values,at+1,check);values.swap(i,at);
        }
    }
    #[test]
    fn exhaust_exactly_once_exit_timeout_cancel_kill_and_release() {
        let mut total=0;
        permute(&mut [0,1,2,3,4],0,&mut |order| {
            let mut g=group();let p=g.owner();let child=add(&mut g,DATA);
            let op=g.retain(child).unwrap();
            let k=wait(&mut g,p,child);
            let mut first=None;let mut exited=false;let mut killed=false;let mut released=false;
            for &event in order {
                if event!=4 && first.is_none() {first=Some(event);}
                match event {
                    0 => { assert_eq!(g.exit(child,67).is_ok(),!killed); exited=!killed; }
                    1|2 => { assert_eq!(g.interrupt(k,if event==1{Timeout}else{Cancel}).is_ok(),first==Some(event)); }
                    3 => { g.kill();killed=true; }
                    _ => { g.release(op).unwrap();released=true; }
                }
                let c=g.counts();
                assert_eq!(c.wakes+c.timeouts+c.cancels,u64::from(first.is_some()));
                assert_eq!(c.wakes,u64::from(first==Some(0)));
                assert_eq!(c.timeouts,u64::from(first==Some(1)));
                assert_eq!(c.publications,u64::from(exited));
                assert_eq!(g.pending(),usize::from(first.is_none()));
                assert_eq!(g.drained(),killed && released);
                if exited && !killed {assert_eq!(g.status(p,child),Ok(Some(67)));}
            }
            assert_eq!(g.service().0,1);assert_eq!(g.counts().releases,1);
            total+=1;
        });
        assert_eq!(total,120);
        println!("WAIT_ORDERS total=120 duplicate=0 stale=0");
    }
    #[test]
    fn process_kill_revokes_real_pending_chooser_and_grant_before_drain() {
        use aios_vfs::selected::{Broker,Channel,Subject,Source::DesktopSelection as Desk, Right};
        struct Handle(Rc<RefCell<Broker>>,Channel);
        impl Endpoint for Handle {fn revoke(&mut self){self.0.borrow_mut().exit(self.1)}}
        let mut b=Broker::new(18,b"Projects").unwrap();
        let subject=Subject{user:4,process:444,service:91,epoch:2};
        let a=b.bind(subject).unwrap();
        let shown=b.present(Desk,4,a,Right::Create,b"demo",4,50).unwrap();
        let grant=b.approve(Desk,4,&shown).unwrap();
        let pending=b.present(Desk,4,a,Right::Create,b"other",5,50).unwrap();
        let rc=Rc::new(RefCell::new(b));
        let mut g=fresh(Handle(rc.clone(),a));
        let p=g.owner(); let child=add(&mut g,DATA);
        let held=g.retain(child).unwrap();wait(&mut g,p,child);
        g.kill();assert!(!g.drained());assert_eq!(g.pending(),0);
        let mut b=rc.borrow_mut();
        assert!(b.approve(Desk,4,&pending).is_err());
        assert!(b.request(a).save(grant,None,b"bad",3,false,||false).is_err());
        let new=b.bind(subject).unwrap();
        assert!(a != new);
        assert!(b.request(new).save(grant,None,b"bad",3,false,||false).is_err());
        let shown=b.present(Desk,4,new,Right::Create,b"demo",4,50).unwrap();
        let own=b.approve(Desk,4,&shown).unwrap();
        g.release(held).unwrap();g.kill();assert!(g.drained());
        b.request(new).save(own,None,b"ok",2,false,||false).unwrap();
    }

    #[test]
    fn exhaustion_cannot_wrap_to_boot_or_revive_a_previous_group() {
        assert_eq!(next_generation(0),None);
        assert_eq!(next_generation(1),Some(2));
        assert_eq!(next_generation(u32::MAX-1),Some(u32::MAX));
        assert_eq!(next_generation(u32::MAX),None);
        let mut a=group();let old=a.owner();let child=add(&mut a,DATA);
        a.kill();
        let mut b=group();let owner=b.owner();let fresh=add(&mut b,DATA);
        assert_eq!(old.raw()as u16,owner.raw()as u16);
        assert_eq!(child.raw()as u16,fresh.raw()as u16);
        assert_eq!(b.identify(old.raw()),Err(Error::Gone));
        assert_eq!(b.exit(child,0),Err(Error::Gone));
        assert_eq!(b.exit(old,0),Err(Error::Gone));
        assert_eq!(b.status(owner,fresh),Ok(None));
    }
}
