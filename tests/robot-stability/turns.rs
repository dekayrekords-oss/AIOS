// Complete native two-turn arithmetic with local, deterministic delivery only.
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use aios_gguf::model::{argmax, build_rope, forward_zone, prompt_capacity, rope_table_floats};
use aios_gguf::par::{stop_after, Stop};
use aios_gguf::{context_gguf, forward, CpuCaps, Error, Gguf, KvCache, ModelConfig, ScratchLayout, Zone};
use aios_bus::ring::{Read, ReadInfo};
use aios_bus::m2::{ContextDelta, ContextSnapshot, LlmRequest, LlmResponse, NO_STOP_TOKEN,
    REQ_FLAG_PROMPT_TOKENS, REQ_FLAG_STOP_ON_EOS, RESP_STATUS_DONE,
    RESP_STATUS_PROMPT_TOO_LONG, DELTA_GOAL};

fn clock_ns() -> u64 {
    static T: AtomicU64 = AtomicU64::new(1000);
    T.fetch_add(137, Ordering::Relaxed)
}
fn yield_() {}
fn out(_: &str) {}
fn out_dec(_: u64) {}
struct Snapshot;
impl Snapshot {
    fn latest(&self, _: u64, raw: &mut [u8]) -> Result<aios_bus::latest::Sample, ()> {
        let f = ContextSnapshot { seq: 1, stamp_ns: 12, plant_tick: 6,
            pos_mm: 240, vel_mm_s: 2, obs_dist_mm: 1500, veto_count: 0,
            stale_count: 0, flags:0, summary_len:0, summary_bytes:[0;160] };
        f.to_bytes(raw).unwrap();
        Ok(aios_bus::latest::Sample::Fresh(aios_bus::header::SampleInfo {
            seq:1, stamp_ns:12, len:ContextSnapshot::BYTES, flags:0, trace_id:11,
        }))
    }
}
struct Pipe(VecDeque<Option<Vec<u8>>>);
impl Pipe {
    fn read(&mut self, raw: &mut [u8]) -> Result<Read, ()> {
        match self.0.pop_front().expect("unplanned empty delivery") {
            Some(v) => {
                raw.copy_from_slice(&v);
                Ok(Read::Sample(ReadInfo { seq:1, stamp_ns:12, len:v.len(),
                    flags:0, trace_id:11, dropped:0 }))
            }
            None => Ok(Read::Empty),
        }
    }
}
struct RingPublisher<'a>(&'a mut Vec<LlmResponse>);
impl RingPublisher<'_> {
    fn publish(&mut self, raw: &[u8], _: u64, id: u64) -> Result<(), ()> {
        let reply = LlmResponse::from_bytes(raw).unwrap();
        assert_eq!(reply.req_id,id);
        self.0.push(reply);
        Ok(())
    }
}
const SHM_PROT_RW: u32 = 3;
// The original worker's metrics slice borrows only the current call's aligned
// 16 words. No host addresses or handles cross the simulated message boundary.
struct Mapping(*mut u64);
impl Mapping {
    fn map(ptr: *mut u64, rights: u32) -> Result<Self, ()> {
        assert!(!ptr.is_null() && rights == SHM_PROT_RW);
        Ok(Self(ptr))
    }
    fn base(&self) -> *mut u8 { self.0.cast() }
}

include!("selected_worker.rs");

fn request(id: u64, prompt: &[u32], max_tokens: u32) -> Vec<u8> {
    let mut q = LlmRequest { req_id:id, trace_id:100+id, seq_id:10+id as u32,
        max_tokens, flags:0, prompt:[0;192], stop_token:NO_STOP_TOKEN };
    q.set_prompt_tokens(prompt).unwrap();
    let mut b = vec![0;LlmRequest::BYTES];
    q.to_bytes(&mut b).unwrap();
    b
}
fn change(i: u64) -> Vec<u8> {
    let m = ContextDelta {stamp_ns:11+i, trace_id:93, seq:i+1, kind:DELTA_GOAL, flags:0,
        value_a:(1 + i as i64) % 4, value_b:0, tag:[0;48]};
    let mut b = vec![0;ContextDelta::BYTES];
    m.to_bytes(&mut b).unwrap();
    b
}
struct Outcome {
    status: isize,
    stats: [u64;KV_METRIC_WORDS],
    replies: Vec<LlmResponse>,
}
fn run(first:&[u32], budget:u32, updates:usize, next:&[u32]) -> Outcome {
    let mut requests = Pipe([Some(request(1,first,budget)),Some(request(2,next,4))].into());
    let mut changes = Pipe([Some(change(0)), None].into());
    for i in 1..=updates { changes.0.push_back(Some(change(i as u64))); }
    changes.0.push_back(None);
    let mut stats = [u64::MAX;KV_METRIC_WORDS];
    let mut replies = Vec::new();
    let status = native_turns(Snapshot, &mut requests, &mut changes, RingPublisher(&mut replies), &mut stats);
    assert!(stats[8..].iter().all(|&x| x==0));
    for (i,r) in replies.iter().enumerate() {
        assert_eq!(r.req_id,i as u64+1);
        assert_eq!(r.trace_id,r.req_id+100);
        assert_eq!(r.seq_id,r.req_id as u32+10);
    }
    if status==0 {
        assert!(changes.0.is_empty() && requests.0.is_empty());
        assert_eq!(stats[..5],[2,1,updates as u64+1,0,0]);
        assert_eq!(replies.len(),2);
        assert_eq!(stats[7],replies.iter().map(|r|u64::from(r.tokens_generated)).sum::<u64>());
        assert!(replies.iter().all(|r|r.status==RESP_STATUS_DONE && r.tokens_generated>0));
    }
    Outcome {status,stats,replies}
}

#[test]
fn live_context_is_request_scoped() {
    assert_eq!((TOKENS,MAX_SEQ,KV_METRIC_WORDS),(4,16,16));
    let next = [1,3];
    let too_big = run(&[3;15],1,1,&next);
    assert_eq!(too_big.status,16);
    assert_eq!(too_big.replies.len(),1);
    assert_eq!(too_big.replies[0].status,RESP_STATUS_PROMPT_TOO_LONG);
    let late_overflow = run(&[2,1],2,1,&[3;14]);
    assert_eq!(late_overflow.status,16);
    assert_eq!(late_overflow.replies.len(),2);
    assert_eq!(late_overflow.replies[1].status,RESP_STATUS_PROMPT_TOO_LONG);
    let exact = run(&[3;14],1,0,&[1;14]);
    assert_eq!(exact.status,0);
    assert_eq!(exact.replies[1].tokens_generated,1);
    println!("LIMITS first_refused=1 second_refused=1 exact_each=1 no_delta=ok");

    let mut attempted=0;
    let mut blocked=0;
    let mut excess=0;
    let mut form=0;
    let mut prefill=0;
    let mut decode=0;
    let mut short=0;
    let mut full=0;
    let mut changed=0;
    for updates in [0,1,2,3,5] {
        let clean = run(&[3],1,updates,&next);
        assert_eq!(clean.status,0);
        for n in 1..=14usize {
            for budget in 1..=4u32 {
                for seed in 0..4usize {
                    let ids: Vec<u32> = (0..n).map(|i|((i+seed)%4) as u32).collect();
                    let reference = run(&ids,budget,0,&next);
                    let actual = run(&ids,budget,updates,&next);
                    attempted+=1;
                    assert_eq!(reference.status,0);
                    let generated=budget.min((15-n) as u32);
                    assert_eq!(reference.replies[0].tokens_generated,generated);
                    let used=2+n+generated as usize-1;
                    let overflow=used+updates.min(3)>MAX_SEQ;
                    if overflow {excess+=1;}
                    assert_eq!(actual.stats[5],reference.stats[5]);
                    assert_eq!(actual.replies[0].text,reference.replies[0].text);
                    if actual.status!=0 {
                        assert_eq!(actual.status,13);
                        assert_eq!(actual.stats[0],1);
                        assert_eq!(actual.replies.len(),1);
                        assert!(overflow,"unexpected worker error");
                        if n==14 {prefill+=1;} else if used==16 {decode+=1;} else {short+=1;}
                        blocked+=1;
                        continue;
                    }
                    if overflow { full+=1; }
                    if actual.stats[6] != clean.stats[6] || actual.replies[1].text!=clean.replies[1].text {
                        changed+=1;
                    }
                    assert_eq!(actual.replies[1].tokens_generated,clean.replies[1].tokens_generated);
                    form+=1;
                }
            }
        }
    }
    println!("NATIVE pairs={attempted} completed={form} stranded={blocked} old_overflow={excess} prefill={prefill} decode={decode} partial={short} recovered={full} second_changed={changed}");
    assert_eq!(attempted,1120);
    assert!(excess>=160);
    assert_eq!(changed,0);
    assert_eq!(blocked,0,"valid second prompts lost in the native worker");
    assert_eq!(form,attempted);
    assert_eq!(excess,full);
    println!("M2_VERIFIED");
}
