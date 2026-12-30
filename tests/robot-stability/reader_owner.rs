include!("link_turns.rs");

mod ownership {
    include!("workspace_owner.rs");
    use work_owner::{Epoch,Classifier,Report};
    use work_runtime::answers::link::Poll as Job;
    use std::io::Write;

    #[derive(Clone,Copy)]
    enum Check { Nothing, Saved(&'static str), Vacant, Busy, Reply, Crash, Short, Loss, Retreat }
    struct Move {
        bytes:Vec<u8>, partial:bool, step:u64,
        health:Option<bool>, check:Check,
    }
    struct Rig {
        io:Probe, script:VecDeque<Move>, bytes:Vec<u8>, pending:bool,
        health:Option<bool>, seq:u64, at:u64, epoch:Option<Epoch>,
        worker:Option<Classifier>, clock:u64, end:bool, refuse:bool,
        frame:Vec<u32>, frames:usize, occupied:usize, calls:usize,
    }
    impl Rig {
        fn new()->Self{
            Self{
                io:Probe::new(&[]),script:VecDeque::new(),bytes:vec![],pending:false,
                health:None,seq:0,at:0,epoch:None,worker:None,clock:7000,end:false,
                refuse:false,frame:vec![0;W*H],frames:0,occupied:0,calls:0,
            }
        }
        fn step(&mut self,b:&[u8],partial:bool,ms:u64,health:Option<bool>,check:Check){
            self.script.push_back(Move{bytes:b.to_vec(),partial,step:ms*1000,health,check});
        }
        fn keys(&mut self,b:&[u8]){self.step(b,false,2,None,Check::Nothing);}
        fn line(&mut self,s:&str){
            for part in s.as_bytes().chunks(6){
                self.keys(&super::keys(std::str::from_utf8(part).unwrap()));
            }
        }
        fn confirm(&mut self){self.keys(&[]);self.keys(&super::chord(29,28));}
        fn exit(&mut self){self.keys(&super::pair(1));self.keys(&super::chord(29,16));self.confirm();}
        fn prompt(&mut self){
            self.keys(&super::chord(56,3)); // Notes
            self.line(super::NOTE);
            self.keys(&super::chord(29,31));
            self.line("report");
            self.confirm();
            self.keys(&super::chord(56,6)); // Settings
            self.step(&[],false,2,Some(true),Check::Nothing);
            self.keys(&super::pair(28));self.confirm();
            self.keys(&super::chord(56,3));
            self.keys(&super::chord(29,23));
            self.line("show wake status");
        }
        fn submitted(&mut self){
            self.prompt();self.confirm();
            self.keys(&[]); // first idle poll publishes exactly once
            self.step(&[],true,2,None,Check::Busy);
        }
        fn check(&mut self,action:Check){
            match action {
                Check::Nothing=>{}
                Check::Vacant=>{
                    let w=self.worker.as_mut().unwrap();
                    assert!(w.vacant());
                    assert_eq!(w.poll(||self.at,|_|panic!("stale request")),Job::Idle);
                }
                Check::Busy=>{
                    assert!(!self.worker.as_ref().unwrap().vacant());self.occupied+=1;
                }
                Check::Reply=>{
                    let mut w=self.worker.take().unwrap();
                    let t=self.at;
                    // Test harness forces the response to precede the next
                    // input observation. No peer join in the owner loop.
                    self.worker=Some(std::thread::spawn(move||{
                        assert_eq!(w.poll(||t,|q|super::cpu::reply(q,"show wake status",true)),Job::Published);
                        w
                    }).join().unwrap());
                    self.calls+=1;
                }
                Check::Saved(tag)=>{
                    let variant=if cfg!(debug_assertions){"checked"}else{"optimized"};
                    let mut out=std::fs::File::create_new(std::path::Path::new(env!("CARGO_TARGET_DIR"))
                        .join(format!("observed-{tag}-{variant}"))).unwrap();
                    let bytes:Vec<u8>=self.frame.iter().flat_map(|p|p.to_le_bytes()).collect();
                    out.write_all(&bytes).unwrap();
                }
                Check::Crash=>{drop(self.worker.take().unwrap());}
                Check::Short=>{self.io.short=self.io.paint+1;}
                Check::Loss=>{self.end=true;}
                Check::Retreat=>{self.clock=7000;}
            }
        }
        fn perform(&mut self)->Report{
            let report=run(self,&HEAP_PIXELS,MASK);
            assert_eq!((self.io.starts,self.io.ends),(1,1));
            assert!(report.cleared && self.io.clean());
            assert!(self.frame.iter().all(|&p|p==0));
            assert!(self.script.is_empty());
            report
        }
    }
    impl Output for Rig {
        fn mode(&self)->Option<Mode>{self.io.mode()}
        fn write(&mut self,m:Mode,x:usize,y:usize,row:&[u32])->usize{
            let n=self.io.write(m,x,y,row);
            if n==row.len(){
                self.frame[y*W..(y+1)*W].copy_from_slice(row);
                if y+1==H{self.frames+=1;}
            }
            n
        }
    }
    impl Device for Rig {
        fn acquire(&mut self)->bool{self.io.acquire()}
        fn wants_reader(&self)->bool{true}
        fn install(&mut self,w:Classifier,epoch:Epoch)->bool{
            assert!(self.worker.is_none() && w.vacant());
            assert_eq!(epoch.elapsed(6999),None);
            assert_eq!(epoch.elapsed(7000),Some(0));
            self.epoch=Some(epoch);self.worker=Some(w);
            !self.refuse
        }
        fn status(&mut self,ms:u64)->Option<[u8;48]>{
            assert_eq!(ms,self.at);
            let up=self.health.take()?;
            self.seq+=1;
            Some(super::mon(self.seq,ms,up).try_into().unwrap())
        }
        fn tick(&mut self)->u64{self.clock}
        fn wait(&mut self){
            let action=self.script.pop_front().expect("owner did not exit");
            self.clock+=action.step;
            self.at=self.epoch.unwrap().elapsed(self.clock).unwrap();
            self.check(action.check);
            self.pending=action.partial;
            self.health=action.health;
            self.bytes=action.bytes;
        }
        fn read(&mut self,out:&mut Batch)->Option<(usize,Drain)>{
            if self.io.attempts<2{return self.io.read(out);}
            self.io.attempts+=1;
            let mut feed=Feed::default();
            if self.end{feed.auxiliary_lost=1;}
            for b in self.bytes.drain(..){
                if let Some(k)=self.io.scans.push(b){self.io.q.push(InputEvent::Key(k));}
            }
            let mut n=0;
            while let Some(x)=self.io.q.pop_for(InputConsumer::Desktop){out[n]=x;n+=1;}
            Some((n,Drain{feed,neutral:!self.pending,audit:self.io.q.audit()}))
        }
        fn notify(&mut self,v:Notice){self.io.notify(v);}
        fn disarm(&mut self){
            if let Some(w)=self.worker.as_mut(){
                assert!(w.vacant());
                assert_eq!(w.poll(||0,|_|panic!("after shutdown")),Job::Closed);
            }
            self.io.disarm();
        }
    }

    #[test]
    fn incomplete_input_cannot_accept_but_held_ctrl_can_finish(){
        let mut d=Rig::new();
        d.prompt();
        d.step(&[],true,2,None,Check::Nothing);
        d.keys(&super::chord(29,28)); // No real quiet observation yet.
        d.keys(&[]);
        d.step(&[29],true,1,None,Check::Vacant);
        d.step(&[],true,1,None,Check::Nothing);
        d.keys(&[28,156,157]); // Complete the chord after a genuine boundary.
        d.keys(&[]);
        d.step(&[],true,1,None,Check::Busy);
        d.step(&[],true,1,None,Check::Saved("before"));
        d.step(&[],true,1,None,Check::Reply);
        d.step(&[],false,1,None,Check::Saved("pending"));
        d.step(&[],false,1,None,Check::Saved("result"));
        d.step(&[],false,1,None,Check::Vacant);
        d.exit();
        let report=d.perform();
        assert_eq!(report.outcome,Ok(()));
        assert_eq!((d.occupied,d.calls),(1,1));
        assert!(report.frames>0 && report.delivered>80);
        assert_eq!(d.io.history[0],Notice::Ready);
        println!("OWNER_LINK posted=1 premature=0 released=1 closed=1");
    }

    #[test]
    fn deadline_and_health_advance_without_a_neutral_poll(){
        for how in 0..3{
            let mut d=Rig::new();
            d.submitted();
            match how{
                0=>d.step(&[],true,750,None,Check::Nothing),
                1=>d.step(&[],true,1,Some(false),Check::Nothing),
                _=>d.step(&[],true,1,Some(true),Check::Crash),
            }
            if how!=2{ d.step(&[],true,1,None,Check::Vacant); }
            let tag=["timeout","down","lost"][how];
            d.step(&[],true,1,None,Check::Saved(tag));
            d.exit();
            let report=d.perform();
            assert_eq!(report.outcome,Ok(()));
            assert_eq!((d.occupied,d.calls),(1,0));
        }
        println!("OWNER_EXPIRY incomplete=3 stale_jobs=0 manual_exit=3");
    }

    #[test]
    fn all_stop_paths_disconnect_and_scrub(){
        let mut denied=Rig::new();
        denied.refuse=true;
        assert_eq!(denied.perform().outcome,Err(Reason::Loss));
        assert!(denied.io.history.is_empty());
        for (action,why) in [(Check::Loss,Reason::Loss),(Check::Retreat,Reason::Clock),
                (Check::Short,Reason::Session(Stop::Transfer))]{
            let mut d=Rig::new();
            d.submitted();
            d.step(&[],true,750,None,action);
            let report=d.perform();
            assert_eq!(report.outcome,Err(why));
            assert_eq!(d.calls,0);
        }
        println!("OWNER_STOPS install=1 loss=1 clock=1 transfer=1 post_stop_delivery=0");
    }

    #[test]
    fn queued_good_status_cannot_resurrect_a_reply(){
        let mut d=Rig::new();
        d.submitted();
        d.step(&[],true,2,None,Check::Reply);
        d.step(&[],true,2,Some(false),Check::Nothing);
        d.step(&[],false,2,Some(true),Check::Vacant);
        d.step(&[],false,2,None,Check::Saved("revoked"));
        d.exit();
        assert_eq!(d.perform().outcome,Ok(()));
        assert_eq!(d.calls,1);
    }
}
