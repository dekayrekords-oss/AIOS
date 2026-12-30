use work_shell::{gauges::{Board,Counters,Reading,View},App,W,H};
use desktop_apps::{app_surface::{PANEL,MINT,AMBER,SOFT},wm::HEAP_PIXELS};
use aios_ps2kbd::{Decoder,InputConsumer,InputEvent as E,InputQueue};
use aios_text_render::PixelFormat;
use work_path::{Output,Mode,Format,Drain,Feed,Path,Reason};
use work_runtime::{Session,State,Stop};
use work_owner::{Batch,Device,Notice};
use std::io::Write;

const MIB:usize=1024*1024;
const SAMPLE:Counters=Counters{cpus:4,allocated_pages:65536,total_pages:262144,
                              used_bytes:12*MIB,heap_bytes:48*MIB};
const MON:&[u8]=&[56,5,133,184];
const NOTES:&[u8]=&[56,3,131,184];
const SETTINGS:&[u8]=&[56,6,134,184];
const LEAVE:&[u8]=&[29,16,144,157];
const ACCEPT:&[u8]=&[29,28,156,157];

#[test]
fn time_and_integrity(){
    let r=Reading{counters:SAMPLE,files:2,slots:8};
    let b=Board::new(50,Some(r));
    assert_eq!(b.view(49),View::Stale);assert_eq!(b.view(1050),View::Snapshot(r));
    assert_eq!(b.view(1051),View::Stale);assert_eq!(b.stamp(),50);
    for f in [Counters{cpus:0,..SAMPLE},Counters{cpus:4097,..SAMPLE},
              Counters{heap_bytes:0,used_bytes:0,..SAMPLE},Counters{used_bytes:48*MIB+1,..SAMPLE},
              Counters{total_pages:0,allocated_pages:0,..SAMPLE},Counters{total_pages:u64::MAX,..SAMPLE},
              Counters{allocated_pages:262145,..SAMPLE}]{
        assert_eq!(Board::new(1,Some(Reading{counters:f,..r})).view(1),View::Offline);
    }
    for (files,slots) in [(0,0),(1,0),(9,8),(0,4097)]{
        assert_eq!(Board::new(1,Some(Reading{files,slots,..r})).view(1),View::Offline);
    }
    assert_eq!(Board::new(0,None).view(0),View::Offline);
}
fn keys(q:&mut InputQueue,bytes:&[u8]){
    let mut dec=Decoder::new();
    for &b in bytes{if let Some(k)=dec.push(b){q.push(E::Key(k));}}
    assert_eq!((dec.malformed(),dec.prefix_restarts(),dec.spurious_releases()),(0,0,0));
}
struct Office {s:Session,q:InputQueue,frame:Vec<u32>}
impl Office {
    fn new()->Self{
        let q=InputQueue::new();
        let mut w=Self{s:Session::start(q.audit(),&HEAP_PIXELS).unwrap(),q,frame:vec![0;W*H]};
        w.key(0,&[]);w
    }
    fn key(&mut self,ms:u64,k:&[u8])->State{
        keys(&mut self.q,k);
        let ev:Vec<_>=std::iter::from_fn(||self.q.pop_for(InputConsumer::Desktop)).collect();
        self.s.turn(ms,&ev,self.q.audit(),|frame|{self.frame.copy_from_slice(frame);W*H}).unwrap()
    }
    fn offer(&mut self,v:Option<Counters>)->bool{
        self.s.measure(v,|f|{self.frame.copy_from_slice(f);W*H}).unwrap()
    }
    fn save(&self,name:&str){
        let profile=if cfg!(debug_assertions){"checked"}else{"optimized"};
        let file=std::path::Path::new(env!("CARGO_TARGET_DIR")).join(format!("meters-{name}-{profile}"));
        let mut fd=std::fs::File::options().write(true).create_new(true).open(file).unwrap();
        let row:Vec<_>=self.frame.iter().flat_map(|n|n.to_le_bytes()).collect();
        fd.write_all(&row).unwrap();fd.sync_all().unwrap();
    }
}
#[test]
fn samples_rate_and_isolation(){
    let mut o=Office::new();let home=o.s.snapshot();
    assert!(!o.offer(Some(SAMPLE)));o.key(10,MON);
    let start=o.s.frames();
    assert!(o.offer(Some(SAMPLE)));o.save("monitor");
    let r=Reading{counters:SAMPLE,files:2,slots:8};
    assert_eq!(o.s.inspect().observed(),Some(View::Snapshot(r)));
    for i in 0..500{o.key(10+i,&[]);assert!(!o.offer(Some(SAMPLE)));}
    assert_eq!(o.s.frames(),start+1);
    o.key(510,&[]);assert!(o.offer(None));o.save("offline");
    assert_eq!(o.s.inspect().observed(),Some(View::Offline));
    o.key(1010,&[]);assert!(o.offer(Some(SAMPLE)));
    o.key(1011,NOTES);o.key(2500,MON);
    assert_eq!(o.s.inspect().observed(),Some(View::Stale));
    let before=o.s.frames();assert!(o.offer(Some(SAMPLE)));assert_eq!(before+1,o.s.frames());
    assert_eq!(o.s.snapshot(),home);assert!(!o.s.inspect().local());
    assert!(o.s.inspect().metrics().is_none());
    o.key(3000,SETTINGS);o.key(3001,&[28,156]);o.key(3003,&[]);o.key(3004,ACCEPT);
    assert!(!o.s.inspect().local());assert!(!o.offer(Some(SAMPLE)));
    println!("GAUGES observed=1 initial_files=2 slots=8 min_ms=500 hidden=off clock_expiry=1 permits=0");
}
#[test]
fn no_effect_during_exit_or_typing(){
    let mut o=Office::new();o.key(1,NOTES);o.key(2,&[30,158]);o.key(3,MON);
    let snapshot=o.s.snapshot();
    assert!(o.offer(Some(SAMPLE)));
    assert_eq!(o.key(1000,LEAVE),State::Question);
    let frames=o.s.frames();
    for _ in 0..1000{assert!(!o.offer(None));}
    assert_eq!(o.s.frames(),frames);assert_eq!(o.key(1020,ACCEPT),State::Question);
    o.key(1030,&[1,129]);assert_eq!(o.s.state(),State::Ready);
    assert_eq!(o.s.snapshot(),snapshot);assert!(!o.s.inspect().local());
    assert_eq!(o.s.inspect().editor().unwrap().text(),"a");
}
#[test]
fn project_slots_track_completed_saves(){
    let mut o=Office::new();o.key(0,NOTES);o.key(1,&[30,158]);
    assert_eq!(o.key(2,&[29,31,159,157]),State::Question);
    o.key(3,&[48,176,30,158,20,148]);o.key(4,&[]);assert_eq!(o.key(5,ACCEPT),State::Ready);
    o.key(6,MON);assert!(o.offer(Some(SAMPLE)));
    let Some(View::Snapshot(r))=o.s.inspect().observed()else{panic!()};
    assert_eq!((r.files,r.slots),(3,8));assert!(!o.s.inspect().local());
}
#[test]
fn match_all_meter_pixels(){
    let mut o=Office::new();o.key(1,MON);
    let c=App::Monitor.client();
    assert_eq!((c.w,c.h),(668,438));
    let mut n=0;
    for (i,v) in [SAMPLE,Counters{allocated_pages:0,used_bytes:0,..SAMPLE},
         Counters{allocated_pages:262144,used_bytes:48*MIB,..SAMPLE},
         Counters{allocated_pages:u64::MAX/4096-1,total_pages:u64::MAX/4096,
                  heap_bytes:usize::MAX,used_bytes:usize::MAX-3,..SAMPLE}].into_iter().enumerate(){
        o.key(10+500*i as u64,&[]);assert!(o.offer(Some(v)));
        for (row,used,total,color) in [(151,v.allocated_pages,v.total_pages,MINT),
                         (216,v.used_bytes as u64,v.heap_bytes as u64,SOFT),(281,2,8,AMBER)]{
            for y in row..row+7{
                for x in 0..620{
                    let yes=((x+1)as u128*total as u128)<=used as u128*620;
                    let expected=(if yes{color}else{PANEL}).to_pixel(PixelFormat::GOP_BGR);
                    let pos=(c.y as usize+y)*W+c.x as usize+24+x;
                    assert_eq!(o.frame[pos],expected,"{pos} / {i} / {x} / {y}");n+=1;
                }
            }
        }
    }
    assert_eq!(n,52080);
    println!("GAUGE_PIXELS checked={n} endpoints=4");
}

struct Owner {q:InputQueue,now:u64,last:u64,reads:usize,refresh:Vec<u64>,ended:bool,refuse:bool,last_tick:u64}
impl Owner {
    fn new()->Self{
        Self{q:InputQueue::new(),now:0,last:0,reads:0,refresh:vec![],ended:false,refuse:false,last_tick:0}
    }
    fn audit(&self,neutral:bool)->Drain{Drain{feed:Feed::default(),audit:self.q.audit(),neutral}}
    fn sample(&mut self,seq:&[u8])->Vec<aios_ps2kbd::SequencedInput>{
        keys(&mut self.q,seq);
        std::iter::from_fn(||self.q.pop_for(InputConsumer::Desktop)).collect()
    }
}
impl Output for Owner {
    fn mode(&self)->Option<Mode>{
        Some(Mode{identity:4096,width:W,height:H,stride:W,bytes:4*W*H,format:Format::Bgr})
    }
    fn write(&mut self,m:Mode,x:usize,y:usize,row:&[u32])->usize{
        assert_eq!(self.mode(),Some(m));assert!(x==0 && y<H && row.len()==W && !self.ended);
        if self.refuse && self.last_tick==self.now && self.refresh.len()==1{0}else{row.len()}
    }
}
impl Device for Owner {
    fn acquire(&mut self)->bool{true}
    fn read(&mut self,b:&mut Batch)->Option<(usize,Drain)>{
        self.reads+=1;
        if self.reads<=2{return Some((0,self.audit(true)));}
        let keys=match self.now{
            1=>MON,1400=>NOTES,2600=>MON,3450=>LEAVE,3452=>ACCEPT,
            n if n>3490=>return None,_=>&[],
        };
        let list=self.sample(keys);
        b[..list.len()].copy_from_slice(&list);
        Some((list.len(),self.audit(!(502..=600).contains(&self.now))))
    }
    fn tick(&mut self)->u64{self.now*1000}
    fn wait(&mut self){self.now+=1;}
    fn notify(&mut self,n:Notice){if let Notice::Repaint(i)=n{assert!(i>self.last);self.last=i;}}
    fn counters(&mut self)->Option<Counters>{
        assert!(!self.ended);self.refresh.push(self.now);self.last_tick=self.now;Some(SAMPLE)
    }
    fn disarm(&mut self){assert!(!self.ended);self.ended=true;}
}
#[test]
fn exact_sampling_schedule(){
    let mut o=Owner::new();
    let result=work_owner::run(&mut o,&HEAP_PIXELS,1_000_000);
    assert_eq!(result.outcome,Ok(()));
    assert!(o.ended && result.cleared);
    assert_eq!(o.refresh,[2,601,1101,2601,3101]);
    assert_eq!(result.refreshes,5);assert_eq!(result.polls,3452);
    println!("METER_OWNER polls=3452 refreshes=5 blocked=99 hidden=1200");
}
#[test]
fn display_fault_during_measurement(){
    let mut o=Owner::new();o.refuse=true;
    let result=work_owner::run(&mut o,&HEAP_PIXELS,1_000_000);
    assert_eq!(result.outcome,Err(Reason::Display));
    assert!(o.ended && !result.cleared);assert_eq!(result.refreshes,0);assert_eq!(o.refresh,[2]);
}
#[test]
fn path_loss_prevents_late_updates(){
    let mut d=Owner::new();
    let mut p=Path::begin(d.audit(true),&HEAP_PIXELS,1_000_000,0,&mut d).unwrap();
    let e=d.sample(MON);p.poll(1000,&e,d.audit(true),&mut d).unwrap();
    assert_eq!(p.focus(),Some(App::Monitor));assert!(!p.counter_due());
    assert!(!p.measure(Some(SAMPLE),&mut d).unwrap());
    p.poll(2000,&[],d.audit(false),&mut d).unwrap();assert!(!p.counter_due());
    p.poll(3000,&[],d.audit(true),&mut d).unwrap();assert!(p.counter_due());
    let mut changed=d.audit(true);changed.feed.controller_error=1;
    assert_eq!(p.poll(4000,&[],changed,&mut d),Err(Reason::Loss));
    assert!(!p.counter_due());assert_eq!(p.measure(None,&mut d),Err(Reason::Loss));
}
