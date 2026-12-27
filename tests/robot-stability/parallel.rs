//! Host-only, virtual slide. The measured control loop has no barrier,
//! channel, join, inference, file I/O or blocking wait on any producer.
//! The artificial camera bank is built by fixtures.py on this runner.
#[path="revision-f/source/user/shared/slide_cdr.rs"]
pub mod slide_cdr;
#[path="revision-f/source/user/shared/slide_page.rs"]
pub mod slide_page;
#[path="revision-f/source/user/shared/slide_control.rs"]
pub mod slide_control;
#[path="revision-f/source/user/shared/vision_wire.rs"]
pub mod vision_wire;
#[path="revision-f/source/user/shared/vision_pixels.rs"]
pub mod vision_pixels;
#[path="revision-f/source/user/shared/vision_policy.rs"]
pub mod vision_policy;
#[path="revision-f/source/kernel/src/desktop/vision_scene.rs"]
pub mod vision_scene;

use std::{thread, time::{Duration,Instant}, sync::atomic::AtomicU64};
use aios_bus::{Config, Error, Kind, LatestPublisher, LatestSample, LatestSubscriber, Region};
use slide_control::{Advice, Grid, HOLD, Model, Rail, ReleaseWatch};
use slide_page::{History, MS, PERIOD, Report};
use vision_wire::{Camera, PIXELS, Reading, ResultPage};
use vision_policy::{Gate, ARMING, BLOCKED, CLEAR, LOST, SIDE, STALE};
use vision_pixels::{classify, PARAM_BYTES};
const BANK: &[u8; PARAM_BYTES] =
    include_bytes!("revision-f/source/user/shared/vision_model.bin");
const ARM: u64 = 250 * MS;
const LENGTH: u64 = 17_000 * MS;
const END: u64 = ARM + LENGTH;
const COUNT: u64 = LENGTH / PERIOD;

#[derive(Clone,Copy)]
struct Clock(Instant);
impl Clock {
    fn now(self) -> u64 { self.0.elapsed().as_nanos() as u64 }
    fn until(self, target: u64) {
        let remaining = target.saturating_sub(self.now());
        if remaining > 0 { thread::sleep(Duration::from_nanos(remaining)); }
    }
    fn ms(self) -> u64 { self.now().saturating_sub(ARM) / MS }
}
fn poll() { thread::sleep(Duration::from_micros(180)); }

// Two dedicated shared-memory topics. Region does not own the memory.
// Allocate and initialize before starting workers. Join all workers before
// freeing it. Each thread attaches its own view. One writer per topic,
// all readers poll, nobody registers a blocking wait.
struct Topic(std::ptr::NonNull<u8>);
impl Topic {
    fn layout() -> std::alloc::Layout {
        std::alloc::Layout::from_size_align(8192, 4096).unwrap()
    }
    fn new(schema: u64, age: u64) -> Self {
        let mem = Self(std::ptr::NonNull::new(
            unsafe { std::alloc::alloc_zeroed(Self::layout()) }).unwrap());
        let cfg = Config::latest(schema,1,128).with_max_age_ns(age);
        unsafe { Region::init(mem.0.as_ptr(), 8192, cfg) }.unwrap();
        mem
    }
    fn addr(&self) -> usize { self.0.as_ptr() as usize }
}
impl Drop for Topic {
    fn drop(&mut self) { unsafe { std::alloc::dealloc(self.0.as_ptr(),Self::layout()); } }
}
unsafe fn attach(addr: usize) -> Region {
    unsafe { Region::attach(addr as *mut u8, 8192, Kind::Latest) }.unwrap()
}
fn fresh(rx: &LatestSubscriber, now: u64, buf: &mut [u8]) -> Option<aios_bus::SampleInfo> {
    match rx.latest(now,buf) {
        Ok(LatestSample::Fresh(i)) => {
            assert_eq!(i.len,buf.len()); assert_ne!(i.seq,0); Some(i)
        }
        Ok(LatestSample::None | LatestSample::Stale{..}) | Err(Error::RetryExhausted) => None,
        other => panic!("unexpected subscriber result {other:?}"),
    }
}

#[repr(C,align(4096))]
struct Memory([AtomicU64;3072]);
impl Memory {
    fn pages(&self) -> (&Camera,&ResultPage,&Report,&History) {
        // Non-overlapping 16K camera, 4K result and 4K report/history.
        // All the readers and writers use atomics and share the same lifetime.
        let p = self.0.as_ptr() as usize;
        unsafe {
            (Camera::mapped(p,16384).unwrap(), ResultPage::mapped(p+16384,4096).unwrap(),
             Report::mapped(p+20480,4096).unwrap(), History::mapped(p+20480,4096).unwrap())
        }
    }
}

fn expose(c:Clock, camera:&Camera, report:&Report) -> Vec<(u64,u64,u64)> {
    let mut images = Vec::with_capacity(520);
    let mut frame = [0; PIXELS];
    let mut due = ARM;
    loop {
        c.until(due);
        let t = c.now();
        if t >= END { break; }
        let ms = (t-ARM)/MS;
        let seq = (t-ARM)/vision_wire::PERIOD+1;
        due = ARM + seq * vision_wire::PERIOD;
        if (3900..4520).contains(&ms) { continue; } // unplug the virtual source
        let um = report.read().map_or(130000, |r| r[2]);
        let scene = match ms {
            6350..6810 => 45, // stationary middle
            7550..8010 => 0,  // no image
            9350..9830 => 21, // side
            10500.. => 1 + (t-ARM-10500*MS) / vision_wire::PERIOD,
            _ => 1,           // empty registered belt
        };
        if scene == 0 { frame.fill(0); }
        else { vision_scene::snapshot(&mut frame,scene,um,false); }
        let id = camera.publish(seq,t,&frame).unwrap();
        images.push((id.seq,id.ns,id.check));
    }
    images
}

fn see(c:Clock,camera:&Camera,page:&ResultPage) -> Vec<Reading> {
    let mut readings = Vec::with_capacity(520);
    let mut p = [0; PIXELS];
    let mut last = 0;
    let mut state = [0;12];
    state[11]=vision_wire::READY;
    page.publish(&state);
    c.until(ARM);
    while c.now()<END {
        if (5100..5760).contains(&c.ms()) {
            c.until(ARM+5760*MS);
            continue;
        }
        let Some(id)=camera.newer(last,&mut p) else {poll();continue};
        let start = c.now();
        state[9]+=id.seq-last-1;
        last=id.seq;
        assert_eq!(vision_wire::pixel_check(&p),id.check);
        if !id.unexpired(start) { continue; }
        let pred = classify(&p,BANK);
        let end = c.now();
        if !id.unexpired(end) || end>=END { continue; }
        let r=Reading{id,start,end,pred};
        state[..8].copy_from_slice(&r.words());
        state[8]+=1;
        state[11]=0;
        page.publish(&state);
        readings.push(r);
    }
    readings
}

fn advise(c:Clock, sensor:usize, advice:usize) -> (Vec<Advice>,u64,u64) {
    // Only this worker publishes suggestions. No authority to move the slide.
    let rx=unsafe { LatestSubscriber::new(attach(sensor)).unwrap() };
    let mut tx=unsafe { LatestPublisher::new(attach(advice)).unwrap() };
    let mut decisions=Vec::with_capacity(COUNT as usize);
    let mut model=Model::new();
    let mut last=0;
    let mut delayed=0;
    let mut buf=[0;80];
    c.until(ARM);
    while c.now()<END {
        let Some(i)=fresh(&rx,c.now(),&mut buf) else {poll();continue};
        if i.seq<=last {poll();continue;}
        last=i.seq;
        let (sensed,um,v)=slide_cdr::decode(&buf).unwrap();
        assert_eq!((sensed,i.seq),(i.stamp_ns,i.trace_id));
        if !slide_page::fresh(sensed,c.now(),slide_page::SENSOR_TTL) {continue;}
        let offset=model.infer(i.seq,um,v);
        let finished=c.now();
        if !slide_page::fresh(sensed,finished,slide_page::SENSOR_TTL) {continue;}
        let a=Advice{seq:decisions.len() as u64+1,tick:i.seq,sensed,finished,offset};
        // Delay a completed, well-formed message beyond the controller lease.
        // Then pause this worker to make sure the stale slot is sampled.
        let fault=delayed==0 && c.ms()>=2400;
        if fault {
            delayed=a.seq;
            c.until(finished+26*MS);
        }
        assert_eq!(tx.publish_polled(&a.bytes(),sensed,i.seq),Ok(a.seq));
        decisions.push(a);
        if fault {c.until(ARM+3150*MS);}
    }
    (decisions,delayed,rx.retry_count())
}

// A separate compute consumer. This branch can read samples but has no
// handle for publishing anything to the controller. Use the SDK's real
// 256x1024x4 fixed-weight network and verify selected results off the clock.
fn network(tick:u64,um:u64,v:i64) -> ([i8;256],[i32;4]) {
    let mm=((um+500)/1000) as i64;
    let mut x=[0;256];
    m1_infer::features(m1_infer::PlantView {
        tick,pos_mm:mm,vel_mm_s:v,obs_dist_mm:500-mm,
    },&mut x);
    let mut y=[0;4];
    m1_infer::forward(&x,&mut [0;1024],&mut y);
    (x,y)
}
fn compute(c:Clock,sensor:usize) -> Vec<(u64,u64,[i32;4])> {
    let rx=unsafe { LatestSubscriber::new(attach(sensor)).unwrap() };
    let mut jobs=Vec::with_capacity(COUNT as usize);
    let mut last=0;
    let mut buf=[0;80];
    c.until(ARM);
    while c.now()<END {
        if (800..2000).contains(&c.ms()) { c.until(ARM+2000*MS);continue; }
        let Some(i)=fresh(&rx,c.now(),&mut buf) else {poll();continue};
        if i.seq<=last {poll();continue;}
        last=i.seq;
        let (stamp,um,v)=slide_cdr::decode(&buf).unwrap();
        assert_eq!((stamp,i.seq),(i.stamp_ns,i.trace_id));
        let y=network(i.seq,um,v).1;
        jobs.push((i.seq,c.now(),y));
    }
    jobs
}
// Check the output without using the optimized forward() or its weights.
fn scalar(x:&[i8;256]) -> [i32;4] {
    fn wt(n:usize) -> i64 {
        let w=(n as u64*1103515245+12345) % (1u64<<31);
        (w%251) as i64-125
    }
    let mut y=[0i64;4];
    for k in 0..1024 {
        let v=x.iter().enumerate().map(|(i,&a)|a as i64*wt(256*k+i)).sum::<i64>().max(0);
        for (o,slot) in y.iter_mut().enumerate() { *slot+=v*wt(262144+1024*o+k); }
    }
    y.map(|v|v as i32)
}

struct Row {
    state:[u64;11], wire:[u8;80], image:Reading, cap:u64, reason:u64,
    observed:u64, accepted:bool, injected:bool, late:u64,
}
fn drive(c:Clock, sensor:usize, advice:usize, camera:&Camera,
         result:&ResultPage, report:&Report, history:&History) -> (Vec<Row>,u64) {
    let mut tx=unsafe {LatestPublisher::new(attach(sensor)).unwrap()};
    let rx=unsafe {LatestSubscriber::new(attach(advice)).unwrap()};
    let mut rail=Rail::new();
    let mut gate=Gate::new(ARM);
    let mut watch=ReleaseWatch::new(ARM);
    let mut grid=Grid{next:ARM,missed:0};
    let mut rows=Vec::with_capacity(COUNT as usize);
    let mut borrowed=[0;40];
    let mut injected=false;
    while grid.next<END {
        c.until(grid.next);
        let polled=c.now();
        if polled<grid.next {continue;}
        let raw=result.read();
        // Cross multiple periods between the initial poll and release.
        let fault=!injected && polled>=ARM+8720*MS;
        if fault {
            injected=true;
            c.until(polled+49*MS);
        }
        let now=c.now();
        if now>=END {break;}
        let late=grid.release_after_sample(&mut watch,polled,now).unwrap();
        let (observed,accepted)=if let Some(i)=fresh(&rx,now,&mut borrowed) {
            let a=Advice::parse(&borrowed);
            assert_eq!((i.trace_id,i.stamp_ns,i.seq),(a.tick,a.sensed,a.seq));
            (a.seq,rail.accept(a,now))
        } else {(0,false)};
        gate.check(raw,camera,now);
        rail.step_with_limit(now,grid.missed,gate.cap as i64);
        let wire=slide_cdr::encode(now,rail.um as u64,rail.speed).unwrap();
        assert_eq!(tx.publish_polled(&wire,now,rail.tick),Ok(rail.tick));
        history.record(rail.tick,now,rail.um as u64,rail.speed,&wire);
        report.publish(&rail.data);
        watch.published(now,c.now());
        rows.push(Row{state:rail.data[..11].try_into().unwrap(),wire,image:gate.latest(),
            cap:gate.cap,reason:gate.reason,observed,accepted,injected:fault,late});
    }
    (rows,rx.retry_count())
}

// The observer sees the shared history only, never the driver's private rows.
// Capture each distinct tick including holds. An overrun fails this trial.
fn observe(c:Clock,report:&Report,history:&History) -> Vec<[u64;5]> {
    let mut records=Vec::with_capacity(COUNT as usize);
    let mut next=1;
    c.until(ARM);
    while c.now()<END+120*MS {
        if let Some(r)=report.read() {
            assert!(r[0]<next+slide_page::ARCHIVE_DEPTH as u64,"observer was overrun");
            while next<=r[0] {
                let Some(row)=history.retained(next) else {break};
                records.push(row);
                next+=1;
            }
        }
        poll();
    }
    records
}

fn crc(bytes:&[u8]) -> u64 {
    let mut v=0xffffu16;
    for b in bytes {
        v^=(*b as u16)<<8;
        for _ in 0..8 { v=if v&0x8000!=0 {(v<<1)^0x1021} else {v<<1}; }
    }
    u64::from(v)
}
fn millis(ns:u64) -> u64 { (ns-ARM)/MS }
fn percentile(x:&[u64],pct:usize) -> u64 {x[(x.len()*pct).div_ceil(100)-1]}

#[test]
fn concurrent_paths() {
    let mem=Memory([const {AtomicU64::new(0)};3072]);
    let (camera,result,report,history)=mem.pages();
    let cdr=Topic::new(0x534c_4944_4543_4452,slide_page::SENSOR_TTL);
    let ai=Topic::new(0x534c_4944_4541_4931,slide_page::MODEL_TTL);
    let sensor=cdr.addr();
    let advice=ai.addr();
    let c=Clock(Instant::now());
    let (images,readings,(decisions,delayed,s_retry),jobs,records,(rows,a_retry))=thread::scope(|s|{
        let producer=s.spawn(|| expose(c,camera,report));
        let vision=s.spawn(|| see(c,camera,result));
        let adviser=s.spawn(|| advise(c,sensor,advice));
        let compute=s.spawn(|| compute(c,sensor));
        let recorder=s.spawn(|| observe(c,report,history));
        let controller=drive(c,sensor,advice,camera,result,report,history);
        (producer.join().unwrap(),vision.join().unwrap(),adviser.join().unwrap(),
         compute.join().unwrap(),recorder.join().unwrap(),controller)
    });
    println!("RUN releases={} recorder={} images={} classifications={} advice={} integer_network={} sensor_retries={} advice_retries={}",
             rows.len(),records.len(),images.len(),readings.len(),decisions.len(),jobs.len(),s_retry,a_retry);
    assert_eq!(rows.len(),records.len());
    assert!(rows.len()>3700 && decisions.len()>3000 && jobs.len()>3000);
    assert!(images.len()>420 && readings.len()>380);
    let mut prev=0;
    for r in &readings {
        assert!(r.id.seq>prev);
        prev=r.id.seq;
        assert!(images.binary_search(&(r.id.seq,r.id.ns,r.id.check)).is_ok());
        assert!(r.id.ns<=r.start && r.start<=r.end && r.end-r.id.ns<90*MS);
    }
    for (i,a) in decisions.iter().enumerate() {
        let r=&rows[(a.tick-1) as usize];
        assert_eq!((a.seq,a.sensed),(i as u64+1,r.state[1]));
        assert_eq!(a.offset,Model::new().infer(a.tick,r.state[2],r.state[3] as i64));
        assert!(a.finished>=a.sensed);
    }
    let mut waited=0;
    let mut expected=0;
    let mut dropped=0;
    let mut explicit=0;
    let mut previous_um=130_000i64;
    let mut previous_t=0;
    let mut peaks=Vec::new();
    let mut last_accepted=0;
    let mut moved=0;
    let mut max_interval=0;
    let mut max_age=0;
    for (i,(r,record)) in rows.iter().zip(&records).enumerate() {
        let [tick,t,um,w,_,flags,source,sensed,done,seq,missed]=r.state;
        let v=w as i64;
        let dt=t-previous_t;
        let slot=(t-ARM)/PERIOD;
        assert!(slot>=expected && slot<COUNT);
        let loss=slot-expected;
        dropped+=loss;
        assert_eq!(r.late,t-(ARM+expected*PERIOD));
        assert_eq!((tick,missed),(i as u64+1,dropped));
        if r.injected {assert!(loss>=12 && v==0);explicit+=loss;}
        else {peaks.push(r.late);}
        expected=slot+1;
        assert_eq!(*record,[tick,t,um,w,crc(&r.wire)]);
        assert_eq!(slide_cdr::decode(&r.wire),Some((t,um,v)));
        let bits=|j:usize|u64::from_le_bytes(r.wire[j..j+8].try_into().unwrap());
        assert_eq!(bits(52),(um as f64/1e6).to_bits());
        assert_eq!(bits(68),(v as f64/1e3).to_bits());
        assert!(matches!(r.cap,0|48|160) && v.unsigned_abs()<=r.cap);
        assert!((20000..=480000).contains(&um));
        assert_eq!(um as i64,(previous_um+v*dt as i64/1_000_000).clamp(20000,480000));
        if r.observed==delayed && delayed!=0 {assert!(!r.accepted);waited+=1;}
        if r.accepted {
            assert!(r.observed>last_accepted);
            assert_eq!(seq,r.observed);
            last_accepted=seq;
        }
        assert_eq!(seq,last_accepted);
        if r.cap>0 {
            assert!(matches!(r.reason,CLEAR|SIDE|ARMING));
            assert!(r.image.id.ns<=t && t-r.image.id.ns<90*MS && r.image.end<=t);
            let ri=readings.binary_search_by_key(&r.image.id.seq,|a|a.id.seq).unwrap();
            assert_eq!(readings[ri],r.image);
            assert!(ri>=2);
            for old in &readings[ri-2..=ri] {
                assert!(r.cap<=vision_policy::limit(old.pred).0);
            }
            assert_eq!(r.image.id.seq,readings[ri-2].id.seq+2);
        }
        if v!=0 {
            moved+=1;
            assert!(dt<=20*MS && flags&HOLD==0 && seq>0 && source<tick && tick-source<=2);
            assert!(sensed<=done && done<=t && t-sensed<=8*MS);
            let a=&decisions[(seq-1) as usize];
            assert_eq!((a.tick,a.sensed,a.finished),(source,sensed,done));
            max_age=max_age.max(t-sensed);
        } else if flags&HOLD!=0 {assert_eq!(previous_um,um as i64);}
        if previous_t!=0 && !r.injected {max_interval=max_interval.max(dt);}
        previous_t=t;
        previous_um=um as i64;
    }
    peaks.sort_unstable();
    let tail=COUNT-expected;
    assert_eq!(COUNT,rows.len() as u64+dropped+tail);
    assert!(delayed>0 && waited>0 && explicit>=12 && moved>1000);
    println!("GRID slots={COUNT} released={} forced_slot_losses={explicit} other_misses={} end_losses={tail} duplicates=0 max_gap_outside_injection_ns={max_interval} p50_late_ns={} p99_late_ns={} worst_late_ns={}",
        rows.len(),dropped-explicit,percentile(&peaks,50),percentile(&peaks,99),peaks.last().unwrap());
    println!("POLICY moved={moved} expired_advice_rejections={waited} max_motion_decision_age_ns={max_age} stale_or_unbounded_motion=0");
    let span=|start:u64,end:u64| {
        let a=rows.partition_point(|r|millis(r.state[1])<start);
        let b=rows.partition_point(|r|millis(r.state[1])<end);
        &rows[a..b]
    };
    let recovery=|a:u64,b:u64| {
        let w=span(a,b);
        assert!(w.iter().filter(|r|r.state[3]!=0 && r.reason==CLEAR).count()>=30,"clear recovery {a}..{b}");
    };
    for (a,b,name,expected_reason) in [
        (2510,3070,"adviser",CLEAR),
        (4080,4480,"camera",STALE),
        (5280,5700,"classifier",STALE),
        (6510,6780,"obstacle",BLOCKED),
        (7700,7950,"no_image",LOST),
    ] {
        let w=span(a,b);
        assert!(w.len()>35 && w.iter().all(|r|r.state[3]==0 && r.state[5]&HOLD!=0),"{name} failed to stop");
        assert!(w.iter().filter(|r|r.reason==expected_reason).count()>25,"missing {name} diagnosis");
        println!("STOP fault={name} stationary_records={} moved=0",w.len());
    }
    let during=span(890,1930);
    let fresh=readings.iter().filter(|r|(890..1930).contains(&millis(r.id.ns))).count();
    let motion=during.iter().filter(|r|r.state[3]!=0).count();
    assert!(fresh>=20 && motion>140);
    assert!(jobs.iter().all(|x|!(890..1930).contains(&millis(x.1))));
    assert!(jobs.iter().filter(|x|x.1<ARM+800*MS).count()>=70);
    assert!(jobs.iter().filter(|x|(2000..2400).contains(&millis(x.1))).count()>=30);
    assert!(!images.iter().any(|i|(3980..4480).contains(&millis(i.1))));
    let stalled_feed=images.iter().filter(|i|(5280..5700).contains(&millis(i.1))).count();
    assert!(stalled_feed>=7);
    assert!(!readings.iter().any(|r|(5280..5700).contains(&millis(r.end))));
    println!("PROGRESS compute_paused_release_rows={} movement_rows={motion} fresh_images={fresh} images_during_classifier_pause={stalled_feed}",during.len());
    for (a,b) in [(3200,3800),(4750,5000),(5990,6270),(7110,7480),(8300,8620),(8890,9250),(10100,10490)] {
        recovery(a,b);
    }
    let side=span(9510,9780);
    assert!(side.iter().filter(|r|r.reason==SIDE && r.state[3]!=0).count()>25);
    assert!(side.iter().all(|r|r.cap<=48));
    let crossing=span(10500,17000);
    let center=crossing.iter().filter(|r|r.reason==BLOCKED).count();
    assert!(center>90 && crossing.iter().filter(|r|r.reason==CLEAR && r.state[3]!=0).count()>100);
    let mut exact=0;
    for &(tick,_,y) in jobs.iter().step_by(127) {
        let r=&rows[(tick-1) as usize];
        let (x,_)=network(tick,r.state[2],r.state[3] as i64);
        assert_eq!(scalar(&x),y);
        exact+=1;
    }
    println!("CROSSCHECK scalar_matches={exact} clear_recoveries=7 slow_side_rows={} blocked_crossing_rows={center} verified_cdr_rows={}",side.len(),records.len());
    println!("CONCURRENT_OK");
}
