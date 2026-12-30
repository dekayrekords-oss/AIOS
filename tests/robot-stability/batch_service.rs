//! Same worker fragments, GGUF CPU engine and typed rings as the bounded
//! service. The host substitutes monotonic time, yield and local endpoints.
//! Poll coordinates are a fairness probe, not a physical latency promise.
use aios_bus::header::{Region,TailRegion};
use aios_bus::m2::*;
use aios_bus::ring::{Publisher,Subscriber,Read};
use aios_gguf::model::{argmax,build_rope,forward_zone,prompt_capacity,rope_table_floats};
use aios_gguf::par::{stop_after,Batch,ChunkStream,Step,Stop,MAX_SLOTS,PREFILL_CHUNK};
use aios_gguf::{forward,tiny_gguf,CpuCaps,Error,Gguf,KvCache,ModelConfig,ScratchLayout,Zone};
use aios_vfs::selected::{Broker,Channel,Subject};
use std::cell::Cell;
use std::time::Instant;
use std::collections::BTreeMap;

thread_local! {
    static TICKS:Cell<usize>=const{Cell::new(0)};
    static FROZEN:Cell<bool>=const{Cell::new(false)};
}
fn clock_ns()->u64 {
    if FROZEN.get(){1}else{1+TICKS.get() as u64 * 1_000_000}
}
fn yield_(){
    let n=TICKS.get();
    assert!(n<20_000,"unbounded service");
    TICKS.set(n+1);
}
fn out(_: &str){}
fn out_dec(_:u64){}
type RingSubscriber=Subscriber;

#[repr(align(4096))]
struct Aligned<const N:usize>([u8;N]);
struct Pipe {
    tx:Publisher,rx:Subscriber,
    _data:Box<Aligned<16384>>,_tail:Box<Aligned<4096>>,
}
impl Pipe {
    fn new(topic:&str)->Self {
        let cfg=topic_config(topic).unwrap();
        let mut data=Box::new(Aligned([0;16384]));
        let mut tail=Box::new(Aligned([0;4096]));
        assert!(cfg.required_bytes().unwrap()<=data.0.len());
        // A uniquely allocated, initialized mapping per pipe. Neither endpoint
        // escapes this object. The backing storage outlives both endpoints.
        let d=unsafe{Region::init(data.0.as_mut_ptr(),data.0.len(),cfg)}.unwrap();
        let t=unsafe{TailRegion::init(tail.0.as_mut_ptr(),tail.0.len())}.unwrap();
        Self{tx:unsafe{Publisher::new(d,t)}.unwrap(),rx:unsafe{Subscriber::new(d,t)}.unwrap(),
             _data:data,_tail:tail}
    }
}
#[derive(Clone)]
struct Received {time:usize,frame:LlmResponse}
struct RingPublisher {
    pipe:Pipe, replies:Vec<Received>, congested:bool, stop:usize, attempts:usize,
}
impl RingPublisher {
    fn new()->Self{Self{pipe:Pipe::new(TOPIC_LLM_RESPONSE),replies:Vec::new(),
        congested:false, stop:usize::MAX, attempts:0}}
    fn is_closed(&self)->bool {self.pipe.tx.is_closed() || TICKS.get()>=self.stop}
    fn publish(&mut self,payload:&[u8],time:u64,id:u64)->Result<u64,aios_bus::Error> {
        self.attempts+=1;
        if self.is_closed(){return Err(aios_bus::Error::Closed);}
        let seq=self.pipe.tx.publish(payload,time,id)?;
        if !self.congested {
            let mut frame=[0;LlmResponse::BYTES];
            let Read::Sample(info)=self.pipe.rx.read(&mut frame).unwrap() else{panic!("missing response")};
            assert_eq!((info.seq,info.len,info.trace_id),(seq,LlmResponse::BYTES,id));
            assert_eq!(frame.as_slice(),payload);
            let msg=LlmResponse::from_bytes(&frame).unwrap();
            assert_eq!(msg.req_id,id);
            self.replies.push(Received{time:TICKS.get(),frame:msg});
        }
        Ok(seq)
    }
}
struct Session {
    owner:Channel, requests:Pipe, responses:RingPublisher,
}
impl Session {
    fn new(owner:Channel)->Self {
        Self{owner,requests:Pipe::new(TOPIC_LLM_REQUEST),responses:RingPublisher::new()}
    }
    fn ask(&mut self,caller:Channel,req:LlmRequest)->bool {
        if caller!=self.owner {return false;}
        let mut bytes=[0;LlmRequest::BYTES];req.to_bytes(&mut bytes).unwrap();
        self.requests.tx.publish(&bytes,clock_ns(),req.trace_id).is_ok()
    }
    fn get(&self,caller:Channel)->Option<&[Received]> {
        (caller==self.owner).then_some(self.responses.replies.as_slice())
    }
    fn run(&mut self,limit:usize,count:u64)->Report{
        TICKS.set(0);
        run_worker(&self.requests.rx,&mut self.responses,limit,count)
    }
}
fn people()->(Broker,Channel,Channel) {
    let mut broker=Broker::new(2,b"Batch").unwrap();
    let mut make=|user|broker.bind(Subject{user,process:0x10004+user,service:4,epoch:1}).unwrap();
    let (a,b)=(make(1),make(2));
    (broker,a,b)
}
fn request(id:u64,n:usize)->LlmRequest{
    let mut r=LlmRequest{req_id:id,trace_id:id*7+11,max_tokens:4,flags:REQ_FLAG_STREAM,
        seq_id:0x6000+id as u32,stop_token:NO_STOP_TOKEN,prompt:[0;192]};
    r.set_prompt_tokens(&vec![3;n]).unwrap();r
}
fn frame_set(e:&[Received])->BTreeMap<u64,Vec<(u32,u32,[u8;160],[u32;2],u32)>> {
    let mut out=BTreeMap::<u64,Vec<_>>::new();
    for r in e {
        let f=&r.frame;
        assert_eq!(f.trace_id,7*f.req_id+11);
        assert_eq!(f.seq_id,0x6000+f.req_id as u32);
        out.entry(f.req_id).or_default().push((f.status,f.chunk_index,f.text,f.chunk_tokens,f.tokens_generated));
    }
    out
}
struct Report {served:u64,done:u64,refused:u64,peak:usize,code:isize,ticks:usize}

include!("batch_fragments.rs");

fn assert_retired(s:&ParSeq<'_>){
    assert!(!s.active);
    assert_eq!((s.kv.total_tokens(),s.kv.promotions(),s.kv.evictions()),(0,0,0));
    assert!(s.prompt_ids.iter().chain(s.ids.iter()).all(|&id|id==0));
    assert_eq!((s.req_id,s.trace_id,s.seq_id,s.flags,s.prompt_len,s.prompt_next,s.pos),(0,0,0,0,0,0,0));
    assert_eq!((s.available,s.max_tokens,s.generated,s.pending),(0,0,0,0));
    assert_eq!((s.chunks.published(),s.chunks.emitted()),(0,0));
    assert_eq!((s.first_ns,s.prefill_start,s.prefill_ns,s.decode_start,s.admitted_ns),(0,0,0,0,0));
}
fn success(r:&Report,count:u64){
    assert_eq!((r.served,r.done,r.refused,r.code),(count,count,0,0));
}
fn real_batch(owner:Channel,num:usize)->(Session,Report){
    let mut s=Session::new(owner);
    for id in 1..=12 {assert!(s.ask(owner,request(id,if id==1{12}else{(id as usize)%4+1})));}
    let rep=s.run(num,12);
    success(&rep,12);
    (s,rep)
}

#[test]
fn one_slot_and_four_slots_are_output_identical_and_short_work_progresses(){
    let (_authority,a,_)=people();
    let (one,serial)=real_batch(a,1);
    let (four,batch)=real_batch(a,4);
    assert_eq!((serial.peak,batch.peak),(1,4));
    let ordered=frame_set(one.get(a).unwrap());
    let mixed=frame_set(four.get(a).unwrap());
    assert_eq!(ordered,mixed);
    for id in 1..=12 {
        let v=&mixed[&id];assert_eq!(v.len(),5);
        for (i,r) in v[..4].iter().enumerate() {
            assert_eq!((r.0,r.1,r.2[0],r.3[0]),(RESP_STATUS_RUNNING,i as u32,b'A',3));
        }
        assert_eq!((v[4].0,v[4].4),(RESP_STATUS_DONE,4));
    }
    let first=|s:&Session,id|s.get(a).unwrap().iter().find(|r|r.frame.req_id==id).unwrap().time;
    let end=|s:&Session,id|s.get(a).unwrap().iter().rev().find(|r|r.frame.req_id==id).unwrap().time;
    assert!(first(&four,2)<first(&four,1));
    assert!(first(&four,2)<first(&one,2));
    assert!(first(&four,4)<end(&four,1));
    assert!(first(&four,1)<=2*4*2);
    assert!(batch.ticks<152 && serial.ticks<152);
    println!("BATCH_FIRST requests=12 slots=4 serial_short={} batch_short={} serial_last={} batch_last={} identical=1",
        first(&one,2),first(&four,2),serial.ticks,batch.ticks);
}

#[test]
fn warmed_serial_and_concurrent_forward_costs_are_observations_only(){
    let (_authority,a,_)=people();let mut one=Vec::new();let mut four=Vec::new();
    for pass in 0..66 {
        for width in if pass%2==0 {[1,4]}else{[4,1]} {
            let start=Instant::now();
            let (s,r)=real_batch(a,width);
            let ns=start.elapsed().as_nanos();
            assert_eq!(r.done,12);assert_eq!(s.get(a).unwrap().len(),60);
            if pass>1 {if width==1 {one.push(ns);}else{four.push(ns);}}
        }
    }
    one.sort_unstable();four.sort_unstable();
    assert_eq!((one.len(),four.len()),(64,64));
    println!("BATCH_COST samples=64 requests_per_sample=12 serial_p50_ns={} serial_p95_ns={} batch_p50_ns={} batch_p95_ns={}",
        one[31],one[60],four[31],four[60]);
}

#[test]
fn ring_pressure_stays_fifo_and_no_request_crosses_an_owner(){
    let (_authority,a,b)=people();
    let (_restart,again,_)=people();
    assert!(a!=b && a!=again);
    let mut left=Session::new(a);let mut right=Session::new(b);
    for id in 1..=16 {
        let r=request(id,1);
        assert!(!left.ask(b,r));assert!(!left.ask(again,r));
        assert!(left.ask(a,r));
    }
    assert_eq!(left.requests.tx.capacity(),16);
    assert_eq!(left.responses.pipe.tx.capacity(),16);
    for id in 17..=8192 {assert!(!left.ask(a,request(id,1)));}
    assert!(left.get(b).is_none() && left.get(again).is_none());
    let mut probe=request(1,1);probe.set_prompt_tokens(&[35]).unwrap();
    assert!(right.ask(b,probe));
    assert!(right.ask(b,request(42,3)));
    let r=right.run(4,1);
    assert_eq!((r.refused,r.done,r.served),(1,1,1));
    assert_eq!(right.get(b).unwrap()[0].frame.status,RESP_STATUS_ERROR);
    assert!(right.get(a).is_none());
    assert!(left.get(a).unwrap().is_empty());
    let passed=left.run(4,16);success(&passed,16);
    let seen:Vec<_>=left.get(a).unwrap().iter().filter(|r|r.frame.status==RESP_STATUS_RUNNING
        && r.frame.chunk_index==0).map(|r|r.frame.req_id).collect();
    assert_eq!(seen,(1..=16).collect::<Vec<_>>());
    assert!(left.get(a).unwrap().iter().all(|t|t.frame.req_id<=16 && t.frame.status!=RESP_STATUS_ERROR));
    assert_eq!(right.get(b).unwrap().len(),6);
    println!("BATCH_QUEUE slots=16 queued=16 refused=8176 owners=2 stale=denied cross=denied");
}

#[test]
fn malformed_work_cannot_starve_accepted_input_or_hide_oversize(){
    let (_authority,a,_)=people();let mut s=Session::new(a);
    assert!(s.ask(a,request(1,11)));
    for id in 2..=15 {
        let mut q=request(id,1);
        if id%2==0 {q.flags=with_prompt_len(q.flags,49).unwrap();}
        else {q.flags=with_prompt_len(0,193).unwrap();}
        assert!(s.ask(a,q));
    }
    assert!(s.ask(a,request(16,1)));
    let result=s.run(4,2);
    assert_eq!((result.done,result.served,result.refused,result.code),(2,2,14,0));
    let frame=s.get(a).unwrap();
    assert_eq!(frame.iter().filter(|r|r.frame.status==RESP_STATUS_ERROR).count(),14);
    let r=frame.iter().find(|r|r.frame.req_id==1).unwrap();
    assert!(r.time<=4);
    assert_eq!(frame.iter().filter(|r|r.frame.status==RESP_STATUS_DONE).count(),2);
    let mut per_tick=BTreeMap::new();
    for x in frame.iter().filter(|x|x.frame.status==RESP_STATUS_ERROR) {
        *per_tick.entry(x.time).or_insert(0usize)+=1;
    }
    assert!(*per_tick.values().max().unwrap()<=PAR_ADMISSIONS);
}

#[test]
fn close_at_every_yield_retires_partial_prompts_kv_and_output(){
    let (_authority,a,_)=people();
    let (_,ref_run)=real_batch(a,4);
    assert!(ref_run.ticks>40);
    for cut in 0..=ref_run.ticks {
        let mut s=Session::new(a);
        for id in 1..=12 {assert!(s.ask(a,request(id,if id==1 {12}else{(id as usize)%4+1})));}
        s.responses.stop=cut;
        let r=s.run(4,12);
        assert_eq!(r.code,10);
        assert_eq!(r.ticks,cut);
        assert!(s.get(a).unwrap().iter().all(|e|e.time<cut));
        assert!(r.done<12);
    }
    println!("BATCH_ABORT cuts={} inflight=0 arena_residue=0",ref_run.ticks+1);
}

#[test]
fn blocked_publisher_is_bounded_even_when_clock_stops(){
    let (_authority,a,_)=people();let mut s=Session::new(a);
    s.responses.congested=true;
    for id in 1..=12 {assert!(s.ask(a,request(id,2)));}
    FROZEN.set(true);
    let r=s.run(4,12);
    FROZEN.set(false);
    assert_eq!(r.code,10);
    assert_eq!(s.responses.attempts,16+PAR_RETRY_LIMIT);
    assert!(r.ticks<=16*2+PAR_RETRY_LIMIT);
    assert!(r.done<12);
    let mut out=RingPublisher::new();out.pipe.tx.close();
    let t=TICKS.get();
    assert_eq!(publish_par(&mut out,&[0;LlmResponse::BYTES],88),Err(10));
    assert_eq!((out.attempts,TICKS.get()),(1,t));
    // Stall a real full ring with a frozen time source. No publisher
    // call may follow a close that happened while yielding.
    let mut busy=RingPublisher::new();
    busy.congested=true;
    let bytes=[0;LlmResponse::BYTES];
    for i in 0..16 {busy.publish(&bytes,1,i).unwrap();}
    FROZEN.set(true);
    for offset in 1..=PAR_RETRY_LIMIT {
        TICKS.set(0);
        busy.stop=offset;
        let before=busy.attempts;
        assert_eq!(publish_par(&mut busy,&bytes,10),Err(10));
        assert_eq!((TICKS.get(),busy.attempts-before),(offset,offset));
    }
    FROZEN.set(false);
    println!("BATCH_RETRY_CLOSE positions={} extra_publishes=0",PAR_RETRY_LIMIT);
    println!("BATCH_STALL full_retries={} closed_attempts=1 frozen=bounded",PAR_RETRY_LIMIT);
}

#[test]
fn complete_cancel_and_reuse_clear_all_slots_and_all_old_backing_rows(){
    let mut buf=[0;4096];let loaded=load_model(&mut buf).unwrap();let cfg=&loaded.cfg;
    let mut memory=[0.625;PAR_ARENA_FLOATS];
    let used=aios_gguf::par::per_seq_kv_floats(cfg.layers as usize,cfg.kv_dim(),MAX_SEQ);
    assert!(used>0 && used<memory.len());
    for was_live in [false,true] {
        memory.fill(0.625);
        {
            let mut seq=ParSeq::new(carve_kv(cfg,&mut memory,MAX_SEQ).unwrap());
            seq.active=was_live;
            seq.prompt_ids.fill(0x7777);seq.ids.fill(3);seq.pending=55;
            seq.prompt_len=48;seq.req_id=101;seq.trace_id=221;seq.first_ns=777;
            seq.kv.begin_token(Zone::Pinned).unwrap();
            seq.cancel();assert_retired(&seq);
        }
        assert!(memory[..used].iter().all(|z|z.to_bits()==0));
        assert!(memory[used..].iter().all(|z|*z==0.625));
    }
    let mut batch=Batch::with_max_active(4);
    for round in 0..4096 {
        for i in 0..4 {assert_eq!(batch.admit(i+1,4),Some(i));batch.note_decoded(i);}
        batch.complete(1);
        assert_eq!(batch.tokens(1),0);
        batch.note_decoded(1);assert_eq!(batch.tokens(1),0);
        assert_eq!(batch.admit(8,2),Some(1));
        batch.cancel_all();
        for i in 0..4 {assert_eq!(batch.tokens(i),0);}
        assert_eq!(batch.active(),0);
        assert_eq!(batch.admitted(),5*(round+1));
    }
    assert_eq!(aios_gguf::par::per_seq_kv_bytes(usize::MAX,4,10),usize::MAX);
    println!("BATCH_REUSE cycles=4096 slots=4 retired=20480 untouched_tail=1");
}

#[test]
fn stop_at_count_preserves_later_input_and_idle_termination(){
    let (_authority,a,_)=people();let mut s=Session::new(a);
    for n in 1..=6 {assert!(s.ask(a,request(n,2)));}
    success(&s.run(4,5),5);
    assert!(!frame_set(s.get(a).unwrap()).contains_key(&6));
    success(&s.run(1,1),1);
    assert_eq!(frame_set(s.get(a).unwrap()).len(),6);
    let idle=s.run(4,0);
    assert_eq!((idle.ticks,idle.code,idle.served,idle.done),(95,0,0,0));
}
