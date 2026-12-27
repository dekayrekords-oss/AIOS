
#[cfg(all(test, target_os="linux", target_arch="x86_64"))]
mod process_loss {
    use super::*;
    use std::fs::{File,OpenOptions};
    use std::os::fd::{AsFd,AsRawFd};
    use std::os::unix::fs::OpenOptionsExt;
    use std::process::{Command,Stdio};
    use std::sync::atomic::Ordering::{Acquire,Release};
    use std::ffi::c_void;

    // Linux runner only. Private zeroed pages, followed by the two existing
    // host-test Topics and a separate page of test instrumentation.
    const TOTAL:usize=11*4096;
    const EVENT:usize=10*4096;
    const LOSS_AT:u64=ARM+2150*MS;
    unsafe extern "C" {
        fn mmap(p:*mut c_void,size:usize,prot:i32,flags:i32,fd:i32,offset:i64)->*mut c_void;
        fn munmap(p:*mut c_void,size:usize)->i32;
        fn clock_gettime(clock:i32, spec:*mut Spec)->i32;
    }
    #[repr(C)]
    struct Spec {sec:i64, nano:i64}
    fn origin()->u64 {
        let mut s=Spec{sec:0,nano:0};
        // CLOCK_MONOTONIC, local runner's shared timebase across both processes.
        assert_eq!(unsafe{clock_gettime(1,&mut s)},0);
        assert!(s.sec>=0 && (0..1_000_000_000).contains(&s.nano));
        s.sec as u64*1_000_000_000+s.nano as u64
    }
    struct Shared(*mut c_void);
    impl Shared {
        fn attach(file:&File)->Self{
            let m=file.metadata().unwrap();
            assert!(m.is_file() && m.len()==TOTAL as u64);
            // PROT_READ | PROT_WRITE, MAP_SHARED, exact file size and page offset.
            let p=unsafe{mmap(std::ptr::null_mut(),TOTAL,3,1,file.as_raw_fd(),0)};
            assert!(!p.is_null() && p as usize!=usize::MAX && p as usize%4096==0);
            Self(p)
        }
        fn addresses(&self)->(usize,usize){
            (self.0 as usize+6*4096,self.0 as usize+8*4096)
        }
        fn prepare(&self){
            for (off,schema,age) in [(6,0x534c_4944_4543_4452,slide_page::SENSOR_TTL),
                (8,0x534c_4944_4541_4931,slide_page::MODEL_TTL)]{
                // Before any subprocess/thread can access this disjoint topic.
                let p=unsafe{self.0.cast::<u8>().add(off*4096)};
                unsafe{Region::init(p,8192,Config::latest(schema,1,128).with_max_age_ns(age))}.unwrap();
            }
        }
        fn memory(&self)->&Memory{
            assert_eq!(std::mem::size_of::<Memory>(),6*4096);
            // Same initialized zero atomic storage as the original in-process test.
            unsafe{ &*self.0.cast::<Memory>() }
        }
        fn event(&self)->&AtomicU64{
            unsafe{ &*self.0.cast::<u8>().add(EVENT).cast::<AtomicU64>() }
        }
    }
    impl Drop for Shared {
        fn drop(&mut self){
            // Only after all references on this side have expired.
            assert_eq!(unsafe{munmap(self.0,TOTAL)},0);
        }
    }
    fn status(which:&str)->i32{
        match which{"advice"=>71,"vision"=>72,"camera"=>73,_=>panic!("unknown scenario")}
    }
    #[test]
    fn child(){
        if std::env::var_os("SCENARIO").is_none(){return;}
        let which=std::env::var("SCENARIO").unwrap();
        let code=status(&which);
        let file=File::from(std::io::stdin().as_fd().try_clone_to_owned().unwrap());
        let mem=Shared::attach(&file);
        let start=std::env::var("ORIGIN").unwrap().parse::<u64>().unwrap();
        let c=Clock(Instant::now().checked_sub(Duration::from_nanos(origin()-start)).unwrap());
        let (camera,page,report,_)=mem.memory().pages();
        let (sensor,advice)=mem.addresses();
        let event=mem.event();
        assert_eq!(event.load(Acquire),0);
        // A real nonzero process exit while the original publisher loop is
        // running. No signal or command is sent to any process.
        thread::scope(|s|{
            s.spawn(move||{
                c.until(LOSS_AT);
                let t=c.now();
                assert!((LOSS_AT..LOSS_AT+500*MS).contains(&t));
                event.store(t,Release);
                std::process::exit(code);
            });
            match code{
                71=>{let _=advise(c,sensor,advice);}
                72=>{let _=see(c,camera,page);}
                73=>{let _=expose(c,camera,report);}
                _=>unreachable!(),
            }
        });
        panic!("producer survived failpoint")
    }
    // Distinct logical session, no in-place resurrection of a writer.
    fn new_session(old:Reading,stale:Advice){
        let mem=Memory([const {AtomicU64::new(0)};3072]);
        let (camera,track,report,history)=mem.pages();
        let cdr=Topic::new(0x534c_4944_4543_4452,slide_page::SENSOR_TTL);
        let ai=Topic::new(0x534c_4944_4541_4931,slide_page::MODEL_TTL);
        let mut tx=unsafe{LatestPublisher::new(attach(cdr.addr())).unwrap()};
        let rx=unsafe{LatestSubscriber::new(attach(cdr.addr())).unwrap()};
        let mut inference=unsafe{LatestPublisher::new(attach(ai.addr())).unwrap()};
        let replies=unsafe{LatestSubscriber::new(attach(ai.addr())).unwrap()};
        let arm=END+900*MS;
        let (mut rail,mut gate,mut model)=(Rail::new(),Gate::new(arm),Model::new());
        let mut sample=[0u64;12];
        sample[..8].copy_from_slice(&old.words());
        assert!(old.id.valid() && stale.seq>0 && !camera.confirms(old.id));
        assert!(!rail.accept(stale,arm));
        assert!(gate.check(Some(sample),camera,arm));
        assert_eq!(gate.cap,0);
        assert_eq!(gate.frames,0);
        assert!(fresh(&rx,arm,&mut [0;80]).is_none());
        assert!(fresh(&replies,arm,&mut [0;40]).is_none());
        let mut frame=[0;PIXELS];
        let mut pictures=0;
        for tick in 1..=48u64{
            let now=arm+tick*PERIOD;
            if tick%8==1{
                pictures+=1;
                vision_scene::snapshot(&mut frame,1,rail.um as u64,false);
                let id=camera.publish(pictures,now-MS,&frame).unwrap();
                let p=classify(&frame,BANK);
                assert_eq!(p.label,0);
                sample[..8].copy_from_slice(&Reading{id,start:now-MS,end:now,pred:p}.words());
                track.publish(&sample);
            }
            gate.check(track.read(),camera,now);
            assert_eq!(gate.cap,if pictures<3{0}else{160});
            if tick>1{
                let mut b=[0;40];let a=fresh(&replies,now,&mut b).unwrap();
                let value=Advice::parse(&b);
                assert_eq!((a.seq,a.trace_id,a.stamp_ns),(tick-1,tick-1,now-PERIOD));
                assert!(rail.accept(value,now));
            }
            rail.step_with_limit(now,0,gate.cap as i64);
            if pictures<3{assert_eq!((rail.um,rail.speed),(130000,0));}
            let w=slide_cdr::encode(now,rail.um as u64,rail.speed).unwrap();
            assert_eq!(tx.publish_polled(&w,now,tick),Ok(tick));
            history.record(tick,now,rail.um as u64,rail.speed,&w);
            report.publish(&rail.data);
            let mut b=[0;80];let t=fresh(&rx,now,&mut b).unwrap();
            assert_eq!((tick,now,&w),(t.seq,t.stamp_ns,&b));
            let (stamp,pos,velocity)=slide_cdr::decode(&b).unwrap();
            let a=Advice{seq:tick,tick,sensed:stamp,finished:now+MS,offset:model.infer(tick,pos,velocity)};
            assert_eq!(inference.publish_polled(&a.bytes(),now,tick),Ok(tick));
            assert_eq!(history.retained(tick).unwrap(),[tick,now,pos,velocity as u64,crc(&b)]);
        }
        assert_eq!(gate.frames,6);
        assert!(rail.um>130000 && rail.speed>0);
        println!("FRESH_EPOCH samples=48 frames=6 stale_inputs_rejected=2 moved_after_three=true");
    }
    #[test]
    fn holds_after_loss(){
        let which=std::env::var("TARGET_LOSS").unwrap();
        let code=status(&which);
        let file=OpenOptions::new().create_new(true).read(true).write(true)
            .mode(0o600).open("private-virtual-pages").unwrap();
        file.set_len(TOTAL as u64).unwrap();
        let shared=Shared::attach(&file);
        shared.prepare();
        let (sensor,advice)=shared.addresses();
        let (camera,result,report,history)=shared.memory().pages();
        let epoch=origin();
        let c=Clock(Instant::now());
        let mut worker=Command::new(std::env::current_exe().unwrap())
            .args(["--exact","process_loss::child","--test-threads=1","--nocapture","--quiet"])
            .env_clear().env("SCENARIO",&which).env("ORIGIN",epoch.to_string())
            .stdin(Stdio::from(file)).spawn().unwrap();
        let (images,readings,decisions,jobs,records,(rows,_),exit)=thread::scope(|s|{
            // Exactly one publisher owns each source. The controller never
            // waits for the isolated process or any reader.
            let reap=s.spawn(move||{let status=worker.wait().unwrap();(status.code(),c.now())});
            let pictures=(code!=73).then(||s.spawn(||expose(c,camera,report)));
            let vision=(code!=72).then(||s.spawn(||see(c,camera,result)));
            let ai=(code!=71).then(||s.spawn(||advise(c,sensor,advice)));
            let compute=s.spawn(|| compute(c,sensor));
            let recorder=s.spawn(|| observe(c,report,history));
            let ctrl=drive(c,sensor,advice,camera,result,report,history);
            (pictures.map(|t|t.join().unwrap()),vision.map(|t|t.join().unwrap()),
             ai.map(|t|t.join().unwrap().0),compute.join().unwrap(),recorder.join().unwrap(),ctrl,reap.join().unwrap())
        });
        let died=shared.event().load(Acquire);
        assert_eq!(exit.0,Some(code));
        assert!((LOSS_AT..LOSS_AT+500*MS).contains(&died) && exit.1>died && exit.1<ARM+3900*MS);
        assert_eq!(rows.len(),records.len());
        assert!(rows.len()>=3700 && jobs.len()>2900);
        assert!(jobs.iter().filter(|j|j.1>exit.1).count()>2500);
        for &(tick,_,y) in &jobs{
            let r=&rows[tick as usize-1];
            assert_eq!(tick,r.state[0]);
            let x=network(tick,r.state[2],r.state[3] as i64).0;
            assert_eq!(scalar(&x),y);
        }
        if let Some(v)=images.as_ref(){assert!(v.len()>415 && v.last().unwrap().1>END-200*MS);}
        if let Some(v)=readings.as_ref(){
            if code==71{assert!(v.len()>370 && v.last().unwrap().end>END-200*MS);}
            else{assert!(v.len()>35 && v.last().unwrap().id.ns<exit.1);}
        }
        if let Some(v)=decisions.as_ref(){assert!(v.len()>2800 && v.last().unwrap().finished>END-200*MS);}
        let last=rows.last().unwrap();
        let last_seen=last.image.id.ns;
        let last_model=last.state[7];
        let (last_source,ttl)=if code==71{(last_model,slide_page::DECISION_NS)}
                else{(last_seen,vision_wire::TTL)};
        assert!(last_source>ARM+1550*MS && last_source<exit.1);
        let cutoff=last_source+ttl;
        let mut prior_t=0;
        let mut pos=130000i64;
        let mut expected=0;
        let mut dropped=0;
        let mut frozen=0;
        let mut moved=0;
        let mut injected=0;
        let mut max_age=0;
        let mut max_vote=0;
        let mut first_hold=None;
        let mut hold_position=None;
        let mut previous=0;
        for (i,(r,&sample)) in rows.iter().zip(&records).enumerate(){
            let [tick,t,um,w,_,flags,source,sensed,done,seq,missed]=r.state;
            let v=w as i64;
            let slot=(t-ARM)/PERIOD;
            assert!(t>prior_t && slot>=expected && slot<COUNT);
            assert_eq!(r.late,t-(ARM+expected*PERIOD));
            dropped+=slot-expected;
            if r.injected {assert!(slot-expected>=12 && v==0);injected+=slot-expected;}
            expected=slot+1;
            assert_eq!(tick,i as u64+1);assert_eq!(missed,dropped);
            assert_eq!(sample,[tick,t,um,w,crc(&r.wire)]);
            assert_eq!(slide_cdr::decode(&r.wire),Some((t,um,v)));
            for (offset,value) in [(52,um as f64/1e6),(68,v as f64/1e3)]{
                assert_eq!(u64::from_le_bytes(r.wire[offset..offset+8].try_into().unwrap()),value.to_bits());
            }
            assert!(matches!(r.cap,0|48|160) && v.unsigned_abs()<=r.cap);
            assert!((20_000..=480_000).contains(&um));
            let dt=t-prior_t;
            assert_eq!(um as i64,(pos+v*dt as i64/1_000_000).clamp(20000,480000));
            if r.accepted {
                assert!(r.observed>previous && r.observed==seq && source>0);
                assert_eq!(rows[source as usize-1].state[1],sensed);
                previous=seq;
            }
            assert_eq!(previous,seq);
            if v!=0{
                assert!(dt<=20*MS && flags&HOLD==0 && seq>0 && source<tick && tick-source<=2);
                assert!(sensed<=done && done<=t && t-sensed<=slide_page::DECISION_NS);
                assert!(r.image.id.unexpired(t) && r.image.end<=t);
                assert!(r.cap<=vision_policy::limit(r.image.pred).0);
                moved+=1;
                max_age=max_age.max(t-sensed);max_vote=max_vote.max(t-r.image.id.ns);
            }
            if t>cutoff || (code!=71 && t==cutoff){
                assert_eq!(v,0);
                assert_eq!(um as i64,pos);
                if code==71{assert!(flags&HOLD!=0);}else{assert_eq!(r.cap,0);}
                first_hold.get_or_insert(t);
                assert_eq!(*hold_position.get_or_insert(um),um);
                frozen+=1;
            }
            pos=um as i64;
            prior_t=t;
        }
        assert!(frozen>=2000 && moved>=100 && injected>=12);
        let tail=COUNT-expected;
        assert_eq!(rows.len() as u64+dropped+tail,COUNT);
        assert!(last.state[1]>END-100*MS);
        let (im,votes,tips)=(images.as_ref().map_or(0,Vec::len),readings.as_ref().map_or(0,Vec::len),decisions.as_ref().map_or(0,Vec::len));
        println!("LOSS worker={which} reaped={code} publisher_exit_ns={died} reap_ns={} final_source_ns={last_source} expiry_ns={cutoff} first_held_release_ns={}",exit.1,first_hold.unwrap());
        println!("CONTROL releases={} motion={moved} held={frozen} expired_travel=0 missing_recorder=0 ticks={} max_decision_age_ns={max_age} max_camera_age_ns={max_vote}",rows.len(),records.len());
        println!("SAMPLING total_slots={COUNT} misses={dropped} deliberate={injected} tail={tail} duplicate_slots=0");
        println!("SURVIVORS dense={} parent_frames={im} parent_classifications={votes} parent_advice={tips}",jobs.len());
        let old=last.image;
        let [_,_,_,_,_,_,tick,sensed,finished,seq,_]=last.state;
        let before=&rows[tick as usize-1].state;
        let stale=Advice{seq,tick,sensed,finished,offset:Model::new().infer(tick,before[2],before[3] as i64)};
        new_session(old,stale);
        println!("LOSS_VERIFIED");
    }
}
