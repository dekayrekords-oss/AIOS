use aios_bus::m2::{LlmRequest,LlmResponse,NO_STOP_TOKEN,REQ_FLAG_PROMPT_TOKENS,
    REQ_FLAG_STOP_ON_EOS,RESP_STATUS_DONE,RESP_STATUS_ERROR,RESP_STATUS_RUNNING};
use aios_bus::ring::{Read,ReadInfo};
use aios_gguf::model::{argmax,build_rope,forward_zone,prompt_capacity,rope_table_floats};
use aios_gguf::par::{stop_after,Batch,ChunkStream,Step,Stop,MAX_SLOTS,PREFILL_CHUNK};
use aios_gguf::{forward,tiny_gguf,CpuCaps,Error,Gguf,KvCache,ModelConfig,ScratchLayout,Zone};
use std::sync::atomic::{AtomicU64,Ordering};
use std::collections::VecDeque;
use std::rc::Rc;
use std::cell::RefCell;
include!("native_queue.rs");

fn out(_: &str) {}
fn out_dec(_: u64) {}
fn yield_() {}
fn clock_ns() -> u64 {
    static CLOCK:AtomicU64=AtomicU64::new(1000);
    CLOCK.fetch_add(100_000,Ordering::Relaxed)
}

#[derive(Default)]
struct Memory {
    incoming: VecDeque<Vec<u8>>,
    reads: usize,
    sent: Vec<(usize,LlmResponse)>,
    retries: usize,
}
type Link=Rc<RefCell<Memory>>;
struct RingSubscriber(Link);
struct RingPublisher(Link);

impl RingSubscriber {
    fn read(&self,out:&mut [u8])->Result<Read,()> {
        let mut state=self.0.borrow_mut();
        let Some(bytes)=state.incoming.pop_front() else {return Ok(Read::Empty)};
        state.reads+=1;
        out[..bytes.len()].copy_from_slice(&bytes);
        Ok(Read::Sample(ReadInfo {seq:state.reads as u64,len:bytes.len(),stamp_ns:clock_ns(),
            flags:0,trace_id:0,dropped:0}))
    }
}
impl RingPublisher {
    fn publish(&mut self,raw:&[u8],_:u64,id:u64)->Result<(),()> {
        let mut state=self.0.borrow_mut();
        if state.retries!=0 {state.retries-=1;return Err(());}
        let item=LlmResponse::from_bytes(raw).unwrap();
        assert_eq!((item.req_id,item.seq_id,item.trace_id),(id,200+id as u32,7000+id));
        let count=state.reads;
        state.sent.push((count,item));
        Ok(())
    }
}
fn input(id:u64,limit:u32,valid:bool)->Vec<u8> {
    let mut msg=LlmRequest{req_id:id,seq_id:200+id as u32,trace_id:7000+id,max_tokens:limit,
        prompt:[0;192],flags:0,stop_token:NO_STOP_TOKEN};
    msg.set_prompt_tokens(if valid { &[1,3] } else { &[1,9999] }).unwrap();
    let mut raw=vec![0;LlmRequest::BYTES];
    msg.to_bytes(&mut raw).unwrap();
    raw
}
fn pump(items:Vec<Vec<u8>>,count:u64,retries:usize,delta:usize)->(Memory,[u64;5]) {
    let link=Rc::new(RefCell::new(Memory{incoming:items.into(),retries,..Memory::default()}));
    let mut stats=[0;5];
    assert_eq!(drive(RingSubscriber(link.clone()),RingPublisher(link.clone()),count,6,delta,&mut stats),0);
    let mem=Rc::try_unwrap(link).ok().unwrap().into_inner();
    assert_eq!(mem.retries,0);
    (mem,stats)
}
fn main() {
    let mut trials=0;
    let mut slow=0;
    let mut worst=0;
    let mut errors=0;
    for m in [0usize,1,2,3,4,5,15,16,17,63,257,1024] {
        for delta in [0usize,1,2] {
            for retries in [0usize,2] {
                let mut seq=vec![input(1,4,true)];
                for k in 0..m {seq.push(input(50+k as u64,4,false));}
                seq.push(input(2,2,true));
                let (records,stats)=pump(seq,0,retries,delta);
                let [done,peak,served,refused,width]=stats;
                assert_eq!((done,served,refused),(2,2,m as u64));
                assert!(peak>=1&&peak<=width&&width>=4);
                assert_eq!(records.reads,m+2);
                assert!(records.incoming.is_empty());
                let mut bad=0;
                let mut replies=[0usize;2];
                let mut first=None;
                for (read,msg) in records.sent {
                    if msg.req_id>=50 {
                        assert_eq!(msg.req_id,50+bad);
                        assert_eq!((msg.status,msg.tokens_generated),(RESP_STATUS_ERROR,0));
                        bad+=1;
                        continue;
                    }
                    let ix=msg.req_id as usize-1;
                    assert!(ix<2 && replies[ix]==0);
                    if ix==0 && first.is_none(){first=Some(read);}
                    if msg.status==RESP_STATUS_DONE {
                        replies[ix]+=1;
                        assert_eq!(msg.tokens_generated,[4,2][ix]);
                    } else {assert_eq!(msg.status,RESP_STATUS_RUNNING);}
                }
                assert_eq!(bad,m as u64);
                assert_eq!(replies,[1,1]);
                let first=first.unwrap();
                slow+=usize::from(first>width as usize);
                worst=worst.max(first);
                errors+=bad;
                trials+=1;
            }
        }
    }
    let mut limited=0;
    let mut stolen=0;
    let mut abandoned=0;
    for count in 1usize..=12 {
        for extra in [0usize,1,2,5,16] {
            for budget in [1u32,4] {
                let jobs=(1..=count+extra).map(|id|input(id as u64,budget,true)).collect();
                let (records,stats)=pump(jobs,count as u64,1,1);
                let done:Vec<_>=records.sent.iter().filter(|(_,r)|r.status==RESP_STATUS_DONE)
                    .map(|(_,x)|x.req_id).collect();
                let mut sorted=done.clone();
                sorted.sort_unstable();
                assert_eq!(stats[0] as usize,done.len());
                assert_eq!(stats[2] as usize,records.reads);
                assert_eq!(stats[3],0);
                assert!(stats[1]<=stats[4]);
                let wanted=(1..=count as u64).collect::<Vec<_>>();
                let untouched=(count+1..=count+extra).map(|i|input(i as u64,budget,true)).collect::<VecDeque<_>>();
                if sorted!=wanted || records.reads!=count || records.incoming!=untouched {stolen+=1;}
                abandoned+=records.reads-done.len();
                limited+=1;
            }
        }
    }
    println!("ADMISSION trials={trials} refused={errors} delayed={slow} max_reads_before_output={worst} count_trials={limited} overread={stolen} abandoned={abandoned}");
    assert_eq!((trials,limited),(72,120));
    assert_eq!((slow,stolen,abandoned),(0,0,0));
    println!("ADMISSION_OK");
}
