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

fn brain(clock:&Clock,cpu:usize,topic:&ResultPage,reply:&ResultPage)->Vec<[u64;10]> {
    pin(cpu);
    let mut model = Inference::new();
    std::hint::black_box(model.propose(1,(1,1,130_000,0)));
    let mut rows = ready_rows::<10>(WINDOWS);
    let mut used = 0usize;
    let mut last = 0;
    let start = clock.start();
    let end = start+DURATION;
    clock.wait(start);
    loop {
        let t = clock.now();
        if t >= end { break; }
        if let Some(m) = topic.read().filter(|r|r[0]>last) {
            let state = observation(m).unwrap();
            let begun=clock.now();
            last = state.0;
            let (mut a,y) = model.propose(used as u64+1,state);
            a.finished = clock.now();
            reply.publish(&pack(a));
            rows[used]=[a.seq,last,a.sensed,begun,a.finished,a.offset as u64,
                        y[0] as u64,y[1] as u64,y[2] as u64,y[3] as u64];
            used += 1;
        } else { std::hint::spin_loop(); }
    }
    rows.truncate(used);
    rows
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
        let spare = due.saturating_sub(clock.now());
        if spare > 1_000_000 { thread::sleep(Duration::from_nanos(spare-600_000)); }
        let now = clock.wait(due);
        if now >= end { break; }
        let seq = used as u64+1;
        let (source,_,um,speed) = topic.read().and_then(observation).unwrap_or((0,0,130_000,0));
        let stamp=clock.now();
        vision_scene::snapshot(&mut img,seq,um,false);
        let written = camera.publish(seq,stamp,&img).unwrap();
        let begin = clock.now();
        let id=camera.newer(seq-1,&mut buf).unwrap();
        assert_eq!(written,id);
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

fn main() {
    boundary_checks();
    let lanes: Vec<_>=std::env::args().skip(1).map(|s|s.parse::<usize>().unwrap()).collect();
    assert!(lanes.len()==3 && lanes[0]!=lanes[1] && lanes[1]!=lanes[2] && lanes[0]!=lanes[2]);
    let clock = &Clock{t:Instant::now(),ready:Barrier::new(3),epoch:AtomicU64::new(0)};
    let (mut a,mut b,mut c,mut d)=(Ram::new(),Ram::new(),Ram::new(),Ram::new());
    let (camera,topic,reply,view)=(a.camera(),b.page(),c.page(),d.page());
    let mut trace = ready_rows::<19>(WINDOWS);
    #[cfg(servo_complete)]
    let mut reports = ready_rows::<7>(WINDOWS);
    let (start,inference,objects) = thread::scope(|scope| {
        #[cfg(servo_complete)]
        let mut bank = Ram::new();
        #[cfg(servo_complete)]
        let (page, history) = bank.journal();
        let model=scope.spawn(||brain(clock,lanes[1],topic,reply));
        let vision=scope.spawn(||eyes(clock,lanes[2],topic,camera,view));
        pin(lanes[0]);
        let mut warm=slide_control::Rail::new();
        for i in 1..=500 {
            warm.step_servo(i*PERIOD_NS,0,0);
            std::hint::black_box(slide_cdr::encode(i*PERIOD_NS,warm.um as u64,warm.speed)).unwrap();
        }
        clock.ready.wait();
        let arm=clock.now()+120_000_000;
        let end=arm+DURATION;
        let mut ctrl = Controller::new(arm);
        clock.epoch.store(arm,Ordering::Release);
        let mut due=arm;
        let mut n=0usize;
        while due<end {
            let wake=clock.wait(due);
            if wake>=end { break; }
            let edge=Release::at(due,wake).unwrap();
            let sample=view.read();
            let proposal=reply.read();
            let decide=clock.now();
            ctrl.issue(edge,decide,sample,proposal,camera,topic).unwrap();
            #[cfg(servo_complete)]
            {
                let sent = clock.now();
                reports[n] = confirm(&mut ctrl,topic,sent,decide,page,history);
            }
            let done=clock.now();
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
        trace.truncate(n);
        (arm,model.join().unwrap(),vision.join().unwrap())
    });
    save("servo-window.bin",&[[start,PERIOD_NS,WINDOWS as u64]]);
    save("servo-control.bin",&trace);
    #[cfg(servo_complete)]
    save("servo-report.bin",&reports[..trace.len()]);
    save("servo-brain.bin",&inference);
    save("servo-eyes.bin",&objects);
    println!("SERVO_RAW windows={} issues={} neural={} vision={} hardware=false",
             WINDOWS,trace.len(),inference.len(),objects.len());
}
