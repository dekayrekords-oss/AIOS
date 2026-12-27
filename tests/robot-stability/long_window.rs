//! Deterministic virtual time, no VM, scheduler or hardware. Exercise all
//! two hours of counters without sleeping for two hours on a shared runner.
use super::*;
use robot_packet as packet;

const SLOTS: u64 = 1_800_000;
const CYCLE: u64 = 75_000;
const TRIAL_END: u64 = ARM + 7_200_000 * MS;

#[derive(Default)]
struct Block {
    adviser:u64, blank:u64, missing:u64, vision:u64, center:u64,
    moving_during_compute_pause:u64, recovered:[u64;6], contact:u64,
    lost_to_pause:u64, after_overrun:bool,
}

// An independent consumer can pause longer than the journal. Detect each
// missing generation and resume from the oldest retained sample.
struct Reader {
    next:u64, count:u64, missing:u64,
    expected:[[u64;5];slide_page::ARCHIVE_DEPTH],
}
impl Reader {
    fn new()->Self {
        Self{next:1,count:0,missing:0,expected:[[0;5];slide_page::ARCHIVE_DEPTH]}
    }
    fn take(&mut self,history:&History,tick:u64)->u64 {
        let gone=self.missing;
        let floor=tick.saturating_sub(143).max(1);
        while self.next<=tick {
            let r=self.next;
            if r<floor {
                assert_eq!(history.retained(r),None);
                self.missing+=1;
            } else {
                let value=self.expected[r as usize%144];
                assert_eq!(history.retained(r),Some(value));
                self.count+=1;
            }
            self.next+=1;
        }
        self.missing-gone
    }
}

struct Optical {
    next:u64, scheduled:u64, exposed:u64, processed:u64,
    voted:[(u64,u64,u64);3],
    buf:[u16;PIXELS], pixels:[u16;PIXELS],
}
impl Optical {
    fn new()->Self {
        Self{next:ARM,scheduled:0,exposed:0,processed:0,voted:[(0,0,0);3],
             buf:[0;PIXELS],pixels:[0;PIXELS]}
    }
    fn advance(&mut self,until:u64,cam:&Camera,page:&ResultPage,um:u64) {
        while self.next + MS <= until && self.next < TRIAL_END {
            let t=self.next;
            self.next+=vision_wire::PERIOD;
            self.scheduled+=1;
            let seq=self.scheduled;
            let ms=((t-ARM)/MS)%300000;
            if (11000..11900).contains(&ms) { continue; }
            let scene=match ms {
                24000..24500 => 0,
                25500..26100 => 43,
                0..32000 | 242000..246000 => 1,
                _ => seq,
            };
            if scene==0 {self.buf.fill(0);}
            else {vision_scene::snapshot(&mut self.buf,scene,um,false);}
            let id=cam.publish(seq,t,&self.buf).unwrap();
            self.exposed+=1;
            if (18000..18700).contains(&ms) {continue;}
            let check=cam.newer(seq-1,&mut self.pixels).unwrap();
            assert_eq!(check,id);
            assert_eq!(self.pixels[..],self.buf[..]);
            let pred=classify(&self.pixels,BANK);
            let row=Reading{id,start:t+1000,end:t+MS,pred};
            assert_eq!(Reading::decode(row.words()),Some(row));
            let mut state=[0;12];
            state[..8].copy_from_slice(&row.words());
            self.processed+=1;
            state[8]=self.processed;
            page.publish(&state);
            self.voted.rotate_left(1);
            self.voted[2]=(seq,t,vision_policy::limit(pred).0);
        }
    }
}

#[test]
fn spans_full_session() {
    let mem=Memory([const { AtomicU64::new(0) };3072]);
    let (camera,page,report,history)=mem.pages();
    let mut init=[0;12];init[11]=vision_wire::READY;page.publish(&init);
    let cdr=Topic::new(0x534c_4944_4543_4452,slide_page::SENSOR_TTL);
    let ai=Topic::new(0x534c_4944_4541_4931,slide_page::MODEL_TTL);
    // Alive for the entire test, one writer for each topic, no waiters.
    let mut tx=unsafe{LatestPublisher::new(attach(cdr.addr())).unwrap()};
    let rx=unsafe{LatestSubscriber::new(attach(cdr.addr())).unwrap()};
    let mut actions=unsafe{LatestPublisher::new(attach(ai.addr())).unwrap()};
    let suggestions=unsafe{LatestSubscriber::new(attach(ai.addr())).unwrap()};
    let mut cycles:[Block;24]=std::array::from_fn(|_|Block::default());
    let mut reader=Reader::new();
    let mut scene=Optical::new();
    let mut watch=ReleaseWatch::new(ARM);
    let mut grid=Grid{next:ARM,missed:0};
    let mut gate=Gate::new(ARM);
    let mut rail=Rail::new();
    let mut m=Model::new();
    let mut observed=0;
    let mut sent=0;
    let mut previous=0;
    let mut packets=0;
    let mut wraps=0;
    let mut computed=0;
    let mut checks=0;
    let mut retired=0;
    let mut fresh_sample=0;
    let mut moves=0;
    let mut holds=0;
    let mut stamp=[0;3];
    let mut max_age=0;
    assert_eq!(PERIOD,4_000_000);
    assert_eq!(slide_page::DEPTH,48);
    assert_eq!(slide_page::ARCHIVE_DEPTH,144);
    assert_eq!(packet::TICK_MASK,2097151);
    while grid.next < TRIAL_END {
        let due=grid.next;
        let idx=(due-ARM)/PERIOD;
        let cycle=&mut cycles[(idx/CYCLE) as usize];
        let poll=due+50_000;
        scene.advance(poll,camera,page,rail.um as u64);
        let sample=page.read();
        let delayed=idx%CYCLE==61_000;
        let now=poll+if delayed {49*MS} else {82_000};
        assert!(now<TRIAL_END);
        let late=grid.release_after_sample(&mut watch,poll,now).unwrap();
        assert_eq!(late,now-due);
        let slot=(now-ARM)/PERIOD;
        assert_eq!(slot,observed+if delayed {12} else {0});
        observed=slot+1;
        assert_eq!(grid.next,ARM+observed*PERIOD);
        let ms=(now-ARM)/MS%300_000;
        let mut buf=[0;40];
        if let Some(i)=fresh(&suggestions,now,&mut buf) {
            let a=Advice::parse(&buf);
            assert_eq!((a.seq,a.tick,a.sensed),(i.seq,i.trace_id,i.stamp_ns));
            if rail.accept(a,now) {
                assert_eq!(a.seq,sent);
                assert!(a.tick<=rail.tick && rail.tick-a.tick<2 && now-a.sensed<=8*MS);
                assert!(a.finished<=now && a.sensed<=a.finished);
                fresh_sample+=1;
            }
        }
        gate.check(sample,camera,now);
        let position=rail.um;
        rail.step_with_limit(now,grid.missed,gate.cap as i64);
        let n=rail.tick;
        assert_eq!(observed,n+grid.missed);
        if delayed {
            assert!(rail.speed==0 && rail.um==position && rail.data[5]&HOLD!=0);
            cycle.after_overrun=true;
        }
        assert_eq!(rail.data[10],grid.missed);
        assert!((20_000..=480_000).contains(&rail.um));
        assert!(rail.speed.unsigned_abs()<=gate.cap);
        if gate.cap>0 {
            let [(i1,_,l1),(i2,_,l2),(i3,t3,l3)]=scene.voted;
            assert!(i1>0 && i1+1==i2 && i2+1==i3 && gate.latest().id.seq==i3);
            assert!(gate.cap<=l1.min(l2).min(l3) && now-t3<90*MS);
        }
        if rail.speed!=0 {
            assert!(n>rail.data[6] && n-rail.data[6]<=2);
            assert_eq!(stamp[(rail.data[6]%3) as usize],rail.data[7]);
            assert!(now-rail.data[7]<=8*MS && rail.data[8]<=now && now-previous<=20*MS);
            assert_eq!(rail.data[5]&HOLD,0);
            assert_eq!(rail.um,position+rail.speed*(now-previous) as i64/1_000_000);
            moves+=1;
            max_age=max_age.max(now-rail.data[7]);
        }
        if rail.data[5]&HOLD!=0 {
            assert!(rail.speed==0 && rail.um==position);
            holds+=1;
        }
        previous=now;
        stamp[(n%3) as usize]=now;
        let wire=slide_cdr::encode(now,rail.um as u64,rail.speed).unwrap();
        assert_eq!(tx.publish_polled(&wire,now,n),Ok(n));
        let mut copy=[0;80];
        let meta=fresh(&rx,now+22000,&mut copy).unwrap();
        assert_eq!((meta.seq,meta.trace_id,meta.stamp_ns),(n,n,now));
        assert_eq!(slide_cdr::decode(&copy),Some((now,rail.um as u64,rail.speed)));
        history.record(n,now,rail.um as u64,rail.speed,&wire);
        let expected=[n,now,rail.um as u64,rail.speed as u64,crc(&wire)];
        reader.expected[n as usize%144]=expected;
        assert_eq!(history.sample(n),Some(expected));
        if n>48 {
            assert_eq!(history.sample(n-48),None);
            assert_eq!(history.sample(n-47),Some(reader.expected[(n-47) as usize%144]));
        }
        if n>144 {
            assert_eq!(history.retained(n-144),None);
            assert_eq!(history.retained(n-143),Some(reader.expected[(n-143) as usize%144]));
            retired+=1;
        }
        if !(22_000..22_760).contains(&ms) {
            cycle.lost_to_pause+=reader.take(history,n);
        }
        report.publish(&rail.data);
        assert_eq!(report.read().unwrap(),rail.data);
        watch.published(now,now+25000);
        if !(5000..5500).contains(&ms) {
            let a=Advice{seq:sent+1,tick:n,sensed:now,finished:now+30000,
                         offset:m.infer(n,rail.um as u64,rail.speed)};
            sent+=1;
            assert_eq!(actions.publish_polled(&a.bytes(),now,n),Ok(sent));
        }
        if n%50==0 && !(8000..10000).contains(&ms) {
            let (x,y)=network(n,rail.um as u64,rail.speed);
            if computed%997==0 {assert_eq!(scalar(&x),y);checks+=1;}
            std::hint::black_box(y);
            computed+=1;
        }
        if n%8==0 {
            packets+=1u32;
            let tag=packets&packet::TAG_MASK;
            if tag==0 {wraps+=1;}
            let key=packet::token(u32::try_from(n).unwrap(),tag);
            let age=((now-rail.data[7])/MS).min(255) as u8;
            let f=packet::Frame{tick:key,position:((rail.um+500)/1000) as u16,goal:rail.data[4] as u16,
                                speed:rail.speed as i16,age_ms:0,flags:rail.data[5] as u8,net_age_ms:age};
            let bytes=f.packet().unwrap();
            let parsed=packet::Frame::parse(&bytes).unwrap();
            assert_eq!(parsed,f);
            assert_eq!(packet::parts(parsed.tick),(n as u32,tag));
            let ack=packet::ack(parsed.tick,true);
            assert_eq!(packet::parse_ack(&ack),Some((key,true)));
            if tag==0 {
                let old=packet::token(n as u32-8*2048,tag);
                assert_ne!(old,key);
                assert_ne!(packet::parse_ack(&packet::ack(old,true)),Some((key,true)));
            }
        }
        let stop=rail.speed==0 && rail.data[5]&HOLD!=0;
        match ms {
            5050..5490=>{assert!(stop && gate.reason==CLEAR);cycle.adviser+=1;}
            8100..9900=>{if rail.speed!=0 {cycle.moving_during_compute_pause+=1;}}
            11150..11850=>{assert!(stop && gate.reason==STALE);cycle.missing+=1;}
            18150..18650=>{assert!(stop && gate.reason==STALE);cycle.vision+=1;}
            24150..24450=>{assert!(stop && gate.reason==LOST);cycle.blank+=1;}
            25650..26050=>{assert!(stop && gate.reason==BLOCKED);cycle.center+=1;}
            _=>{}
        }
        for (z,begin) in [6000,12500,19500,24800,26900,244500].into_iter().enumerate() {
            if ms>=begin && ms<begin+500 && rail.speed!=0 && gate.reason==CLEAR {cycle.recovered[z]+=1;}
        }
        if ms>=32000 && ms<242000 && gate.reason==BLOCKED {cycle.contact+=1;}
        if idx%CYCLE==CYCLE-1 && observed%(6*CYCLE)==0 {
            println!("BOUNDARY slots={observed} tick={n} losses={} captured={} held={} turns={wraps}",
                     grid.missed,reader.count,holds);
        }
    }
    scene.advance(TRIAL_END+MS,camera,page,rail.um as u64);
    assert_eq!(scene.scheduled,1+(TRIAL_END-1-ARM)/vision_wire::PERIOD);
    assert_eq!(scene.scheduled,216001);
    assert!(scene.processed>210000 && scene.processed<scene.exposed && scene.exposed<scene.scheduled);
    assert_eq!(reader.count+reader.missing,rail.tick);
    assert_eq!(observed,SLOTS);
    assert_eq!(grid.next,TRIAL_END);
    assert_eq!(grid.missed,24*12);
    assert_eq!(rail.tick+grid.missed,SLOTS);
    assert_eq!(watch.counters()[3..6].iter().sum::<u64>(),grid.missed);
    assert_eq!(retired,rail.tick-144);
    assert!(wraps>100 && moves>500000 && holds>100000 && computed>32000 && checks>30);
    assert!(fresh_sample>1_750_000);
    for row in &cycles {
        assert_eq!(row.lost_to_pause,47);
        assert_eq!((row.adviser,row.missing,row.vision,row.blank,row.center),(110,175,125,75,100));
        assert!(row.after_overrun && row.contact>5000 && row.moving_during_compute_pause>350);
        assert!(row.recovered.iter().all(|x|*x>90));
    }
    println!("WINDOW logical_seconds=7200 ticks={} lost_slots={} forced_interruptions=24 last_tick={} moves={moves} holds={holds} max_decision_age_ns={max_age}",rail.tick,grid.missed,rail.tick);
    println!("OBSERVE ring_checks={} reader_rows={} deliberate_expiries={} tag_wraps={wraps} packets={packets} archive_turnovers={retired}",rail.tick,reader.count,reader.missing);
    println!("STREAM scheduled={} images={} classifications={} proposals={sent} accepted={fresh_sample} network_outputs={computed} scalar_matches={checks}",scene.scheduled,scene.exposed,scene.processed);
    println!("ENDURANCE_OK");
}
