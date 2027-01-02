//! Unprivileged wall-clock test of the actual Rust control, CDR and vision paths.
//! No camera, motor, GPU or privileged scheduling APIs are opened.
#[path="revision-f/source/user/shared/slide_control.rs"] pub mod slide_control;
#[path="revision-f/source/user/shared/slide_cdr.rs"] pub mod slide_cdr;
#[path="revision-f/source/user/shared/slide_page.rs"] pub mod slide_page;
#[path="revision-f/source/user/shared/vision_wire.rs"] pub mod vision_wire;
#[path="revision-f/source/user/shared/vision_policy.rs"] pub mod vision_policy;
#[path="revision-f/source/user/shared/vision_pixels.rs"] pub mod vision_pixels;
#[path="revision-f/source/kernel/src/desktop/vision_scene.rs"] pub mod vision_scene;
#[path="revision-f/source/user/m1_rt_ctrl/src/timing.rs"] pub mod timing;
mod servo;
mod servo_infer;
#[cfg(motion_peer)]
mod motion_peer;
#[cfg(motion_relief)]
mod motion_relief;
use servo::{Controller,Words,WINDOWS,DURATION,pack,observation};
use servo_infer::Inference;
use timing::{Release,PERIOD_NS};
use vision_wire::{Camera,ResultPage,Reading,PIXELS};
use std::{sync::{Barrier,atomic::{AtomicU64,Ordering}}, thread, time::{Instant,Duration},
          fs::OpenOptions, io::{BufWriter,Write}};
const MODEL: &[u8;vision_pixels::PARAM_BYTES] =
    include_bytes!("revision-f/source/user/shared/vision_model.bin");

#[repr(C,align(4096))]
struct Ram([u64;2048]);
impl Ram {
    fn new()->Self { Self([0;2048]) }
    #[cfg(servo_complete)]
    fn journal(&mut self) -> (&slide_page::Report, &slide_page::History) {
        // The mapped types cover distinct bytes [0,1024) and [1024,4096).
        // Keep both borrows tied to this worker's exclusive backing storage.
        let base = self.0.as_mut_ptr() as usize;
        unsafe {
            (slide_page::Report::mapped(base,4096).unwrap(),
             slide_page::History::mapped(base,4096).unwrap())
        }
    }
    fn camera(&mut self)->&Camera {
        // The exclusive borrow retains the aligned, zero-filled storage for
        // this entire scope. Only the camera thread writes through this view.
        unsafe { Camera::mapped(self.0.as_mut_ptr() as usize,16384).unwrap() }
    }
    fn page(&mut self)->&ResultPage {
        // Each page has its own fresh backing allocation and single producer.
        unsafe { ResultPage::mapped(self.0.as_mut_ptr() as usize,4096).unwrap() }
    }
}
unsafe extern "C" {
    fn sched_setaffinity(pid:i32,size:usize,mask:*const u64)->i32;
    fn sched_getcpu()->i32;
}
fn pin(cpu:usize) {
    let mut mask = [0u64;16];
    mask[cpu/64] = 1<<(cpu%64);
    // PID zero designates only this calling worker. No host policy changes.
    assert_eq!(unsafe{sched_setaffinity(0,std::mem::size_of_val(&mask),mask.as_ptr())},0);
    assert_eq!(unsafe{sched_getcpu()},cpu as i32);
}
// Linux x86-64, hosted simulation only. Keep the spare thread on
// the same physical core. No priority or scheduler class changes.
#[repr(C)]
struct Stamp { sec:i64, nsec:i64 }
unsafe extern "C" {
    fn sched_getaffinity(pid:i32,size:usize,mask:*mut u64)->i32;
    fn clock_gettime(id:i32, out:*mut Stamp)->i32;
}
fn bind_pair(a:usize,b:usize) {
    let mut target=[0u64;16];
    assert!(a!=b && a<1024 && b<1024);
    for cpu in [a,b] { target[cpu/64]|=1<<(cpu%64); }
    let n=std::mem::size_of_val(&target);
    let mut seen=[0u64;16];
    // SAFETY: both arrays span the declared length, PID 0 is the caller.
    assert_eq!(unsafe{sched_setaffinity(0,n,target.as_ptr())},0);
    assert_eq!(unsafe{sched_getaffinity(0,n,seen.as_mut_ptr())},0);
    assert_eq!(seen,target);
}

fn probe_cpu(clock:&Clock)->[u64;4] {
    let first=clock.now();
    let mut stamp=Stamp{sec:0,nsec:0};
    // SAFETY: Linux CLOCK_THREAD_CPUTIME_ID and an initialized timespec.
    assert_eq!(unsafe{clock_gettime(3,&mut stamp)},0);
    let last=clock.now();
    // SAFETY: sched_getcpu has no arguments and reads the current CPU.
    let cpu=unsafe{sched_getcpu()};
    assert!(first<=last && stamp.sec>=0 && (0..1_000_000_000).contains(&stamp.nsec) && cpu>=0);
    [first,last,stamp.sec as u64*1_000_000_000+stamp.nsec as u64,cpu as u64]
}

fn summarize_cpu(rows:&[[u64;4]],trace:&[[u64;19]],a:usize,b:usize) {
    assert_eq!(rows.len(),trace.len());
    assert!(!rows.is_empty());
    let (mut homes,mut changes,mut total_gaps)=(0,0,0);
    let mut worst=0;
    for (i,(&[lo,hi,cpu,logical],row)) in rows.iter().zip(trace).enumerate() {
        assert!(row[1]<=lo && lo<=hi && hi<=row[2]);
        assert!(logical==a as u64 || logical==b as u64);
        homes+=usize::from(logical==a as u64);
        worst=worst.max(hi-lo);
        if i!=0 {
            let [previous,limit,spent,on]=rows[i-1];
            assert!(limit<=lo && cpu>=spent);
            changes+=usize::from(logical!=on);
            if row[4]>0 || hi-previous>=1_250_000 || trace[i-1][3]>=row[0] {
                if total_gaps<64 {
                    println!("THREAD_GAP {} {} {} {} {} {} {} {}",i,row[4],lo-limit,hi-previous,
                             cpu-spent,on,logical,lo-trace[i-1][3]);
                }
                total_gaps+=1;
            }
        }
    }
    let [first,_,spent,_]=rows[0];
    let [_,last,time,_]=*rows.last().unwrap();
    println!("THREAD_CLOCK samples={} primary={} sibling={} changes={} wide={} max_probe_ns={} elapsed_ns={} consumed_ns={}",
             rows.len(),homes,rows.len()-homes,changes,total_gaps,worst,last-first,time-spent);
}

struct Clock {
    t:Instant, ready:Barrier, epoch:AtomicU64,
}
impl Clock {
    fn now(&self)->u64 { self.t.elapsed().as_nanos() as u64 }
    fn wait(&self,due:u64)->u64 {
        loop {
            let t = self.now();
            if t >= due { return t; }
            std::hint::spin_loop();
        }
    }
    fn start(&self)->u64 {
        self.ready.wait();
        loop {
            let a = self.epoch.load(Ordering::Acquire);
            if a != 0 { return a; }
            std::hint::spin_loop();
        }
    }
}
fn ready_rows<const N:usize>(n:usize)->Vec<[u64;N]> {
    let mut v = vec![[0;N];n];
    for row in &mut v { *row=std::hint::black_box([0;N]); }
    v
}
fn save<const N:usize>(name:&str,rows:&[[u64;N]]) {
    let mut f = BufWriter::new(OpenOptions::new().create_new(true).write(true).open(name).unwrap());
    for row in rows { for &value in row { f.write_all(&value.to_le_bytes()).unwrap(); } }
    f.flush().unwrap();
}

// Both workers already consult the same monotonic clock. Keep private,
// prefaulted interval records. No per-cycle diagnostic syscall, shared
// atomics, console output or second producer of JointState messages.
const OBSERVATION_NS:u64=250_000;
struct Watch {
    start:u64, previous:u64, longest:u64, count:usize, wide:usize,
    intervals:Vec<[u64;3]>,
}
impl Watch {
    fn prepare()->Self {
        Self{start:0,previous:0,longest:0,count:0,wide:0,
            intervals:ready_rows(if cfg!(servo_watch){4096}else{0})}
    }
    fn arm(&mut self,epoch:u64) { self.start=epoch;self.previous=epoch; }
    #[inline(always)]
    fn mark(&mut self,now:u64,work:bool) {
        if !cfg!(servo_watch) || now<self.start {return;}
        let delta=now.checked_sub(self.previous).expect("monotonic worker");
        self.longest=self.longest.max(delta);
        self.count+=1;
        if delta>=OBSERVATION_NS {
            if let Some(row)=self.intervals.get_mut(self.wide) {
                *row=[self.previous-self.start,now-self.start,work as u64];
            }
            self.wide+=1;
        }
        self.previous=now;
    }
    #[inline]
    fn wait(&mut self,c:&Clock,due:u64)->u64 {
        if !cfg!(servo_watch) {return c.wait(due);}
        loop {
            let now=c.now();
            self.mark(now,false);
            if now>=due {return now;}
            std::hint::spin_loop();
        }
    }
    fn finish(&self,name:&str) {
        if !cfg!(servo_watch) {return;}
        assert!(self.count>0 && self.previous>=self.start+DURATION);
        println!("OBSERVED {} {} {} {} {}",name,self.count,self.previous-self.start,self.longest,self.wide);
        for &[left,right,work] in self.intervals.iter().take(self.wide) {
            println!("OBS_GAP {} {} {} {}",name,left,right,work);
        }
        // Truncation cannot produce a positive result.
        assert!(self.wide<=self.intervals.len());
    }
}
fn watch_controls() {
    if !cfg!(servo_watch) {return;}
    let mut w=Watch::prepare();
    w.arm(100);
    w.mark(99,false);
    w.mark(100,false);
    w.mark(100+OBSERVATION_NS-1,true);
    w.mark(100+2*OBSERVATION_NS-1,false);
    w.mark(100+3*OBSERVATION_NS,true);
    assert_eq!((w.count,w.wide,w.longest),(4,2,OBSERVATION_NS+1));
    assert_eq!(w.intervals[0],[OBSERVATION_NS-1,2*OBSERVATION_NS-1,0]);
    assert_eq!(w.intervals[1],[2*OBSERVATION_NS-1,3*OBSERVATION_NS,1]);
    println!("OBS_CONTROLS valid=4 gaps=2 threshold_ns={}",OBSERVATION_NS);
}

#[cfg(not(motion_peer))]
fn brain(clock:&Clock,cpu:usize,topic:&ResultPage,reply:&ResultPage)->(Vec<[u64;10]>,Watch) {
    pin(cpu);
    let mut model = Inference::new();
    std::hint::black_box(model.propose(1,(1,1,130_000,0)));
    let mut rows = ready_rows::<10>(WINDOWS);
    let mut used = 0usize;
    let mut last = 0;
    let mut watch=Watch::prepare();
    let start = clock.start();
    watch.arm(start);
    let end = start+DURATION;
    watch.wait(clock,start);
    let mut busy=false;
    loop {
        let t = clock.now();
        watch.mark(t,busy);
        busy=false;
        if t >= end { break; }
        if let Some(m) = topic.read().filter(|r|r[0]>last) {
            let state = observation(m).unwrap();
            let begun=clock.now();
            watch.mark(begun,true);
            busy=true;
            last = state.0;
            let (mut a,y) = model.propose(used as u64+1,state);
            a.finished = clock.now();
            watch.mark(a.finished,true);
            reply.publish(&pack(a));
            rows[used]=[a.seq,last,a.sensed,begun,a.finished,a.offset as u64,
                        y[0] as u64,y[1] as u64,y[2] as u64,y[3] as u64];
            used += 1;
        } else { std::hint::spin_loop(); }
    }
    rows.truncate(used);
    (rows,watch)
}

fn eyes(clock:&Clock,cpu:usize,topic:&ResultPage,camera:&Camera,view:&ResultPage)->Vec<Words> {
    pin(cpu);
    // Reserve the possible partial final frame with 33,333,333ns periods.
    let mut rows = ready_rows::<12>(1 + (DURATION/vision_wire::PERIOD) as usize);
    let mut img = [0;PIXELS];
    let mut buf = [0;PIXELS];
    vision_scene::snapshot(&mut img,19,130_000,false);
    std::hint::black_box(vision_pixels::classify(&img,MODEL));
    let mut ready = [0;12];
    ready[11]=vision_wire::READY;
    view.publish(&ready);
    let start = clock.start();
    let end = start+DURATION;
    let mut due = start;
    let mut used = 0usize;
    while due < end {
        // Keep the original exposure grid for its independent gap check.
        // For the paired profile align every third classifier dispatch
        // with a control edge. Sensor readout has a 100 us lead time.
        // Calculate 30 Hz from the epoch so fractional ns cannot drift.
        #[cfg(motion_peer)]
        let classify_at = start + PERIOD_NS
            + ((due-start) / vision_wire::PERIOD) * 1_000_000_000 / 30;
        #[cfg(motion_peer)]
        let capture_at = classify_at - 100_000;
        #[cfg(not(motion_peer))]
        let capture_at = due;
        if capture_at >= end { break; }
        let spare = capture_at.saturating_sub(clock.now());
        if spare > 1_000_000 { thread::sleep(Duration::from_nanos(spare-600_000)); }
        let now = clock.wait(capture_at);
        if now >= end { break; }
        let seq = used as u64+1;
        let (source,_,um,speed) = topic.read().and_then(observation).unwrap_or((0,0,130_000,0));
        let stamp=clock.now();
        vision_scene::snapshot(&mut img,seq,um,false);
        let written = camera.publish(seq,stamp,&img).unwrap();
        #[cfg(not(motion_peer))]
        let begin = clock.now();
        let id=camera.newer(seq-1,&mut buf).unwrap();
        assert_eq!(written,id);
        // Never credit camera transport or waiting as classification.
        // On a slow readout proceed immediately and record the true time.
        #[cfg(motion_peer)]
        let begin = clock.wait(classify_at);
        let pred=vision_pixels::classify(&buf,MODEL);
        let r=Reading{id,start:begin,end:clock.now(),pred};
        let mut packet=[0;12];
        packet[..8].copy_from_slice(&r.words());
        packet[8..].copy_from_slice(&[source,um,speed as u64,due]);
        view.publish(&packet);
        rows[used]=packet;
        used+=1;
        due += (1+(now-due)/vision_wire::PERIOD)*vision_wire::PERIOD;
    }
    rows.truncate(used);
    rows
}

#[cfg(servo_complete)]
fn confirm(ctrl:&mut Controller, topic:&ResultPage, sent:u64, stamp:u64,
           page:&slide_page::Report, history:&slide_page::History) -> [u64;7] {
    let packet = topic.read().unwrap();
    let wire: [u8;80] = core::array::from_fn(|i| packet[1+i/8].to_le_bytes()[i%8]);
    let (s, um, speed) = slide_cdr::decode(&wire).unwrap();
    let rail = &mut ctrl.rail;
    assert_eq!((packet[0],s,um,speed,packet[11]),
               (rail.tick,stamp,rail.um as u64,rail.speed,rail.data[5]));
    let check = history.record_cdr(rail.tick, stamp, um, speed, &wire) as u64;
    rail.data[16..26].copy_from_slice(&packet[1..11]);
    rail.data[29] = rail.data[29].max(sent.checked_sub(stamp).unwrap());
    page.publish(&rail.data);
    let actual = page.read().unwrap();
    let stored = history.sample(rail.tick).unwrap();
    assert_eq!(actual,rail.data);
    assert_eq!(stored,[actual[0],actual[1],actual[2],actual[3],check]);
    assert_eq!(&actual[16..26],&packet[1..11]);
    [stored[0],sent,stored[1],stored[2],stored[3],actual[5],stored[4]]
}

fn boundary_checks() {
    use slide_control::{Rail,Advice,HOLD};
    let mut r=Rail::new();
    let t=PERIOD_NS;
    r.step_servo(t,0,160);
    let mut a=Advice{seq:1,tick:1,sensed:t,finished:t+1,offset:0};
    assert!(!r.accept_servo(a,3*t+1));
    assert!(r.accept_servo(a,2*t));
    r.step_servo(2*t,0,160);
    assert_eq!(r.speed,1);
    r.step_servo(3*t+1,0,160);
    assert!(r.speed==0 && r.data[5]&HOLD != 0);
    a=Advice{seq:2,tick:3,sensed:3*t+1,finished:3*t+2,offset:0};
    assert!(r.accept_servo(a,4*t));
    r.step_servo(4*t,1,160);
    assert!(r.speed==0 && r.data[5]&HOLD != 0);
    assert!(!r.accept_servo(Advice{seq:3,..a},4*t+1));
    let mut original=Rail::new();
    original.step(t,0);
    assert!(original.accept(Advice{seq:1,tick:1,sensed:t,finished:t+1,offset:0},5*t));
    original.step(5*t,0);
    assert!(original.speed>0);
    let edge=Release::at(t,3*t+17).unwrap();
    assert_eq!((edge.skipped,edge.next_ns),(2,4*t));
    assert!(Release::at(t,t-1).is_none() && Release::at(t,u64::MAX).is_none());
    println!("SERVO_BOUNDARIES two_ms=true old_grid=true no_catchup=true");
}

// Replay only after all three live threads have returned. The wide
// arithmetic, feature construction and two matrix products are separate
// from the timed M1 implementation. These calls earn no timing credit.
#[cfg(servo_complete)]
mod reference {
    use super::*;
    const WEIGHTS: &[u8; 256*1024+4*1024] =
        include_bytes!("revision-f/source/sdk/m1_infer/weights.bin");

    fn rows<const N:usize>(name:&str, capacity:usize)->Vec<[u64;N]> {
        let file = format!("servo-{name}.bin");
        let info=std::fs::symlink_metadata(&file).unwrap();
        let n=usize::try_from(info.len()).unwrap();
        assert!(info.is_file() && n>0 && n<=capacity*N*8 && n%(N*8)==0);
        let bytes=std::fs::read(&file).unwrap();
        assert_eq!(n,bytes.len());
        bytes.chunks_exact(8*N).map(|part| core::array::from_fn(|k| {
            u64::from_le_bytes(part[8*k..8*k+8].try_into().unwrap())
        })).collect()
    }

    fn scores(tick:u64,velocity:i64) -> [i32;4] {
        // Position in mm and distance to the 500 mm end sum to 500.
        // The feature generator observes only the low 31 bits. Compute
        // modulo 2^31 at each step, including negative velocities.
        let mask=0x7fff_ffff;
        let mut x=[0i64;256];
        let mut s=(tick*0x9e37_79b1+500)
            .wrapping_add((velocity as u64).wrapping_mul(0x85eb_ca6b)) & mask;
        for (i,v) in x.iter_mut().enumerate() {
            s=(s*1_103_515_245 + 12_345 + i as u64) & mask;
            *v=(s%251) as i64-125;
        }
        let (w1,w2)=WEIGHTS.split_at(256*1024);
        let mut y=[0i64;4];
        // |dot| <= 256 * 128 * 125. Even a full column of 1,024
        // such activations times 128 fits exactly in i64.
        for (h,row) in w1.chunks_exact(256).enumerate() {
            let mut dot=0i64;
            for (&w,&a) in row.iter().zip(&x) {
                dot=dot.wrapping_add((w as i8 as i64).wrapping_mul(a));
            }
            if dot>0 {
                for j in 0..4 { y[j]+=dot*(w2[j*1024+h] as i8 as i64); }
            }
        }
        // The live network accumulates in two's-complement i32.
        y.map(|z| z as i32)
    }

    fn check_advice(row:&[u64;10],ctrl:&[u64;19],seq:u64)->bool {
        if row[0]!=seq || row[1]!=ctrl[5] || row[2]!=ctrl[2] ||
           !(20_000..=480_000).contains(&ctrl[6]) ||
           (ctrl[7] as i64).unsigned_abs()>160 || ctrl[5]>WINDOWS as u64 {
            return false;
        }
        let speed=ctrl[7] as i64;
        let votes=scores(ctrl[5],speed);
        let dx=ctrl[6] as i64-250_000;
        let clearance=166_000-dx.abs()-8*(dx.signum()*speed).max(0);
        let braking=[312,1012,1837,2812,3887,5112,6462,7912,9512,11237]
            .into_iter().filter(|&cut| clearance<=cut).count() as i64;
        let influence=i64::from((votes[0].rem_euclid(21)-10).abs());
        let offset=-dx.signum()*braking.max(influence);
        row[5]==offset as u64 && row[6..]==votes.map(|v| v as u64)
    }

    fn check_view(row:&Words,ctrl:&[[u64;19]],seq:u64)->bool {
        if row[0]!=seq || row[8]>ctrl.len() as u64 { return false; }
        let pose=if row[8]==0 {
            if seq!=1 { return false; }
            (130_000,0)
        } else {
            let source=&ctrl[row[8] as usize-1];
            if source[5]!=row[8] || source[2]>row[1] { return false; }
            (source[6],source[7])
        };
        if (row[9],row[10])!=pose { return false; }
        let mut img=[0;PIXELS];
        vision_scene::snapshot(&mut img,seq,pose.0,false);
        let check=vision_wire::pixel_check(&img);
        let v=vision_pixels::classify(&img,MODEL);
        [row[2],row[5],row[6],row[7]]==[check,v.label,v.rect.pack(),v.score]
    }

    pub(super) fn run() {
        let ctrl=rows::<19>("control",WINDOWS);
        let net=rows::<10>("brain",WINDOWS);
        let expected=WINDOWS/1000*30;
        let frames=rows::<12>("eyes",expected+1);
        assert_eq!((ctrl.len(),net.len()),(WINDOWS,WINDOWS));
        assert!((expected..=expected+1).contains(&frames.len()));
        for (i,(sample,state)) in net.iter().zip(&ctrl).enumerate() {
            let seq=i as u64+1;
            assert_eq!(state[5],seq);
            assert!(check_advice(sample,state,seq),"advice mismatch at {seq}");
        }
        for (i,packet) in frames.iter().enumerate() {
            assert!(check_view(packet,&ctrl,i as u64+1),"image mismatch at {}",i+1);
        }
        let mid=WINDOWS/2;
        let mut refused=0;
        for field in [0,1,2,5,6,7,8,9] {
            let mut bad=net[mid];
            bad[field]^=1;
            assert!(!check_advice(&bad,&ctrl[mid],mid as u64+1));
            refused+=1;
        }
        let m=expected/2;
        for field in [0,2,5,6,7,8,9,10] {
            let mut bad=frames[m];
            bad[field]^=if field==8 { u64::MAX } else { 1 };
            assert!(!check_view(&bad,&ctrl,m as u64+1));
            refused+=1;
        }
        println!("M1_REPLAY decisions={} votes={} offsets={} exposures={} refused={} retired=true",
                 net.len(),4*net.len(),ctrl.len(),frames.len(),refused);
    }
}

fn main() {
    #[cfg(servo_complete)]
    if std::env::args().skip(1).eq(["--verify-retired"].map(String::from)) {
        reference::run();
        return;
    }
    boundary_checks();
    watch_controls();
    let lanes: Vec<_>=std::env::args().skip(1).map(|s|s.parse::<usize>().unwrap()).collect();
    assert!(lanes.len()==3 || lanes.len()==4);
    for (i,&v) in lanes.iter().enumerate() { assert!(v<1024 && !lanes[..i].contains(&v)); }
    let pair=lanes.get(3).copied();
    #[cfg(motion_peer)]
    let reserve = motion_peer::reserve_cpu(&lanes);
    let workers = if cfg!(motion_peer) { 4 } else { 3 };
    let clock = &Clock{t:Instant::now(),ready:Barrier::new(workers),epoch:AtomicU64::new(0)};
    let (mut a,mut b,mut c,mut d)=(Ram::new(),Ram::new(),Ram::new(),Ram::new());
    let (camera,topic,reply,view)=(a.camera(),b.page(),c.page(),d.page());
    #[cfg(motion_peer)]
    let mut extra = Ram::new();
    #[cfg(motion_peer)]
    let pair_ai = motion_peer::Pair::new(reply, extra.page());
    let mut trace = ready_rows::<19>(WINDOWS);
    let mut sensor=Watch::prepare();
    #[cfg(not(motion_relief))]
    let mut timing=pair.map(|_|ready_rows::<4>(WINDOWS));
    #[cfg(motion_relief)]
    let timing: Option<Vec<[u64;4]>> = None;
    #[cfg(servo_complete)]
    let mut reports = ready_rows::<7>(WINDOWS);
    #[cfg(motion_relief)]
    let mut relay_bank = Ram::new();
    #[cfg(motion_relief)]
    let relay = {
        assert!(pair.is_none());
        motion_relief::checks();
        motion_relief::Relay::new(clock,topic,view,camera,relay_bank.journal(),
            std::mem::take(&mut trace),std::mem::take(&mut reports))
    };
    let (start,(inference,model_sensor),objects) = thread::scope(|scope| {
        #[cfg(all(servo_complete,not(motion_relief)))]
        let mut bank = Ram::new();
        #[cfg(all(servo_complete,not(motion_relief)))]
        let (page, history) = bank.journal();
        #[cfg(not(motion_peer))]
        let model=scope.spawn(||brain(clock,lanes[1],topic,reply));
        #[cfg(all(motion_peer,not(motion_relief)))]
        let first = scope.spawn(|| pair_ai.run(clock,lanes[1],topic,0));
        #[cfg(all(motion_peer,not(motion_relief)))]
        let second = scope.spawn(|| pair_ai.run(clock,reserve,topic,1));
        #[cfg(motion_relief)]
        let first = scope.spawn(|| pair_ai.run(clock,lanes[1],topic,0,&relay));
        #[cfg(motion_relief)]
        let second = scope.spawn(|| pair_ai.run(clock,reserve,topic,1,&relay));
        let vision=scope.spawn(||eyes(clock,lanes[2],topic,camera,view));
        pin(lanes[0]);
        if let Some(other)=pair {
            bind_pair(lanes[0],other);
            std::hint::black_box(probe_cpu(clock));
        }
        let mut warm=slide_control::Rail::new();
        for i in 1..=500 {
            warm.step_servo(i*PERIOD_NS,0,0);
            std::hint::black_box(slide_cdr::encode(i*PERIOD_NS,warm.um as u64,warm.speed)).unwrap();
        }
        clock.ready.wait();
        let arm=clock.now()+120_000_000;
        let end=arm+DURATION;
        #[cfg(not(motion_relief))]
        let mut ctrl = Controller::new(arm);
        #[cfg(motion_relief)]
        relay.arm(arm);
        sensor.arm(arm);
        clock.epoch.store(arm,Ordering::Release);
        #[cfg(motion_relief)]
        relay.lead(arm,&pair_ai);
        #[cfg(not(motion_relief))]
        let mut due=arm;
        #[cfg(not(motion_relief))]
        let mut n=0usize;
        #[cfg(not(motion_relief))]
        while due<end {
            let wake=sensor.wait(clock,due);
            if wake>=end { break; }
            if let Some(log)=&mut timing { log[n]=probe_cpu(clock); }
            let edge=Release::at(due,wake).unwrap();
            let sample=view.read();
            #[cfg(not(motion_peer))]
            let proposal=reply.read();
            #[cfg(motion_peer)]
            let proposal=pair_ai.read(n);
            let decide=clock.now();
            ctrl.issue(edge,decide,sample,proposal,camera,topic).unwrap();
            #[cfg(servo_complete)]
            {
                let sent = clock.now();
                reports[n] = confirm(&mut ctrl,topic,sent,decide,page,history);
            }
            let done=clock.now();
            sensor.mark(done,true);
            let data=&ctrl.rail.data;
            let actual=topic.read().and_then(observation).unwrap();
            assert_eq!(actual,(data[0],decide,data[2],data[3] as i64));
            let v=ctrl.gate.latest();
            trace[n]=[due,wake,decide,done,edge.skipped,data[0],data[2],data[3],data[5],
                      data[6],data[7],data[8],data[9],v.id.seq,v.id.ns,v.pred.label,
                      ctrl.gate.cap,ctrl.gate.reason,data[4]];
            n+=1;
            due=edge.next_ns;
        }
        if cfg!(servo_watch) {sensor.wait(clock,end);}
        #[cfg(not(motion_relief))]
        trace.truncate(n);
        #[cfg(not(motion_peer))]
        let answers = model.join().unwrap();
        #[cfg(motion_peer)]
        let workers = (first.join().unwrap(),second.join().unwrap());
        #[cfg(motion_relief)]
        {
            (trace,reports) = relay.finish();
        }
        #[cfg(motion_peer)]
        let answers = pair_ai.retire(arm,&trace,workers.0,workers.1);
        (arm,answers,vision.join().unwrap())
    });
    if let (Some(other),Some(log))=(pair,timing) {
        summarize_cpu(&log[..trace.len()],&trace,lanes[0],other);
    }
    sensor.finish("control");
    model_sensor.finish("inference");
    save("servo-window.bin",&[[start,PERIOD_NS,WINDOWS as u64]]);
    save("servo-control.bin",&trace);
    #[cfg(servo_complete)]
    save("servo-report.bin",&reports[..trace.len()]);
    save("servo-brain.bin",&inference);
    save("servo-eyes.bin",&objects);
    println!("SERVO_RAW windows={} issues={} neural={} vision={} hardware=false",
             WINDOWS,trace.len(),inference.len(),objects.len());
}
