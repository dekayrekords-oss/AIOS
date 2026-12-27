use aios_bus::m2::{
    LlmRequest, LlmResponse, NO_STOP_TOKEN, REQ_FLAG_PROMPT_TOKENS, REQ_FLAG_STOP_ON_EOS,
    RESP_STATUS_DONE, RESP_STATUS_ERROR, RESP_STATUS_RUNNING,
};
use aios_gguf::model::{argmax, prompt_capacity, top_k};
use aios_gguf::par::{stop_after, Batch, ChunkStream, Stop};
use aios_gguf::{tiny_gguf, Error, Gguf, KvCache, ModelConfig, ScratchLayout, Zone};
use std::sync::atomic::{AtomicU64,Ordering};

include!("sample_body.rs");

fn out(_: &str) {}
fn out_dec(_: u64) {}
fn yield_() {}
fn clock_ns() -> u64 {
    static NS:AtomicU64 = AtomicU64::new(10_000);
    NS.fetch_add(100_000, Ordering::Relaxed)
}

#[derive(Default)]
struct RingPublisher { events: Vec<LlmResponse>, retries: usize }
impl RingPublisher {
    fn publish(&mut self, buf: &[u8], _: u64, id: u64) -> Result<(),()> {
        if self.retries > 0 {
            self.retries -= 1;
            return Err(());
        }
        let message=LlmResponse::from_bytes(buf).unwrap();
        assert_eq!(message.req_id,id);
        self.events.push(message);
        Ok(())
    }
}
fn request(id:u64, n:u32) -> LlmRequest {
    let mut req=LlmRequest{
        req_id:id,trace_id:7000+id,seq_id:100+id as u32,
        flags:0,stop_token:NO_STOP_TOKEN,max_tokens:n,prompt:[0;192],
    };
    req.set_prompt_tokens(&[1,3]).unwrap();
    req
}
fn finite_cases() -> usize {
    let mut cases=0;
    for len in [1usize,2,3,4,7,32,65,257] {
        for seed in 0..32usize {
            let x:Vec<f32>=(0..len).map(|i|match (i*17+seed*7+i*i)%17 {
                0=>f32::MIN, 1=>f32::MAX, 2=>-0.0,3=>0.0,4=>f32::from_bits(1),v=>v as f32-10.0
            }).collect();
            let mut order:Vec<usize>=(0..len).collect();
            order.sort_by(|&a,&b|x[b].partial_cmp(&x[a]).unwrap().then(a.cmp(&b)));
            assert_eq!(argmax(&x),Ok(order[0]));
            for k in [1,(len+1)/2,len] {
                let mut output=vec![991;k+2];
                assert_eq!(top_k(&x,k,&mut output),Ok(k));
                assert_eq!(output[..k],order[..k]);
                assert_eq!(output[k..],[991,991]);
                cases+=1;
            }
        }
    }
    let mut out=[42usize;2];
    assert_eq!(argmax(&[]),Err(Error::BufferTooSmall));
    for k in [0usize,2,3] {
        assert_eq!(top_k(&[f32::NAN],k,&mut out),Err(Error::BufferTooSmall));
        assert_eq!(out,[42,42]);
    }
    assert_eq!(top_k(&[1.0,4.0,2.0],3,&mut out),Err(Error::BufferTooSmall));
    assert_eq!(out,[42,42]);
    cases
}
fn main() {
    let finite=finite_cases();
    let bad_values=[f32::NAN,f32::from_bits(0xffc0_1234),f32::INFINITY,f32::NEG_INFINITY];
    let (mut cases,mut greedy,mut ranked,mut dirty)=(0,0,0,0);
    for n in [1usize,2,4,7,31,64,127] {
        for i in 0..n {
            for bad in bad_values {
                let mut x:Vec<f32>=(0..n).map(|j| ((j*11+13)%23) as f32).collect();
                x[i]=bad;
                cases+=1;
                greedy+=usize::from(argmax(&x).is_ok());
                for k in [1,(n+1)/2,n] {
                    let mut out=vec![791;k+3];
                    ranked+=usize::from(top_k(&x,k,&mut out).is_ok());
                    dirty+=usize::from(out.iter().any(|&v|v!=791));
                }
            }
        }
    }
    println!("SELECT finite={finite} invalid={cases} greedy_accepted={greedy} ranked_accepted={ranked} output_mutated={dirty}");
    assert_eq!((finite,cases),(768,944));

    let mut buf=[0u8;4096];
    let loaded=load_model(&mut buf).unwrap();
    let n=loaded.cfg.context_len.min(MAX_SEQ);
    let layout=ScratchLayout::new(&loaded.cfg,n).unwrap();
    let mut work=vec![0f32;layout.total_floats()];
    let mut scratch=layout.split(&mut work).unwrap();
    assert_eq!(scratch.logits.len(),4);
    let (mut trials,mut leaked,mut lost,mut alive,mut reuse,mut early,mut valid_prefix)=(0,0,0,0,0,0,0);
    for damaged in [0usize,1] {
        for prefix in [0usize,1] {
            for column in 0..4usize {
                for bad in bad_values {
                    trials+=1;
                    let mut a=[0f32;1024];
                    let mut b=[0f32;1024];
                    let mut slots=[ParSeq::new(carve_kv(&loaded.cfg,&mut a,n).unwrap()),
                                   ParSeq::new(carve_kv(&loaded.cfg,&mut b,n).unwrap())];
                    let mut batch=Batch::with_max_active(2);
                    let mut ring=RingPublisher::default();
                    for (slot,seq) in slots.iter_mut().enumerate() {
                        let req=request(slot as u64+1,if slot==damaged {1+prefix as u32}else{2});
                        assert!(admit_par(seq,&mut batch,&loaded,&req,1,&mut ring,n).unwrap());
                        assert!(batch.is_active(slot));
                    }
                    let neighbor=1-damaged;
                    let clean=[0.0f32,1.0,0.0,5.0];
                    if prefix==1 {
                        scratch.logits.copy_from_slice(&clean);
                        assert!(sample_par(&mut slots[damaged],damaged,&mut batch,&loaded,&mut scratch,&mut ring,n).unwrap());
                        assert_eq!(ring.events.len(),1);
                        assert_eq!(ring.events[0].status,RESP_STATUS_RUNNING);
                        valid_prefix+=1;
                    }
                    scratch.logits.copy_from_slice(&clean);
                    assert!(sample_par(&mut slots[neighbor],neighbor,&mut batch,&loaded,&mut scratch,&mut ring,n).unwrap());
                    let neighbor_kv=slots[neighbor].kv.total_tokens();
                    let start=ring.events.len();
                    ring.retries=2;
                    scratch.logits.copy_from_slice(&clean);
                    scratch.logits[column]=bad;
                    let outcome=sample_par(&mut slots[damaged],damaged,&mut batch,&loaded,&mut scratch,&mut ring,n);
                    let responses=&ring.events[start..];
                    let id=damaged as u64+1;
                    if outcome!=Ok(false) || responses.len()!=1 || !responses.iter().all(|x|
                        x.req_id==id && x.trace_id==7000+id && x.seq_id==100+id as u32
                        && x.status==RESP_STATUS_ERROR && x.tokens_generated==0
                        && x.tok_per_sec_x100==0 && x.chunk_token_count==0
                        && x.text[0]!=0) {leaked+=1;}
                    if slots[damaged].active || batch.is_active(damaged) || slots[damaged].kv.total_tokens()!=0 {
                        lost+=1;
                    }
                    if slots[damaged].generated!=prefix || batch.tokens(damaged)!=prefix as u32 {early+=1;}
                    if !slots[neighbor].active || !batch.is_active(neighbor) || slots[neighbor].kv.total_tokens()!=neighbor_kv
                        || slots[neighbor].generated!=1 || batch.active()!=1 {continue;}
                    scratch.logits.copy_from_slice(&clean);
                    assert!(!sample_par(&mut slots[neighbor],neighbor,&mut batch,&loaded,&mut scratch,&mut ring,n).unwrap());
                    let end=ring.events.last().unwrap();
                    assert_eq!((end.req_id,end.status,end.tokens_generated),(neighbor as u64+1,RESP_STATUS_DONE,2));
                    alive+=1;
                    assert_eq!(batch.active(),0);
                    for slot in 0..2 {
                        let req=request(10+slot as u64,1);
                        assert!(admit_par(&mut slots[slot],&mut batch,&loaded,&req,1,&mut ring,n).unwrap());
                    }
                    for (slot,seq) in slots.iter_mut().enumerate(){
                        scratch.logits.copy_from_slice(&clean);
                        assert!(!sample_par(seq,slot,&mut batch,&loaded,&mut scratch,&mut ring,n).unwrap());
                        let msg=ring.events.last().unwrap();
                        assert_eq!((msg.req_id,msg.status,msg.tokens_generated),(10+slot as u64,RESP_STATUS_DONE,1));
                        reuse+=1;
                        seq.cancel();
                    }
                    assert_eq!(batch.active(),0);
                }
            }
        }
    }
    println!("BATCH trials={trials} valid_prefix={valid_prefix} wrong_terminal={leaked} slot_dirty={lost} invalid_advanced={early} neighbor_done={alive} reusable={reuse}");
    assert_eq!((trials,valid_prefix,alive,reuse),(64,32,64,128));
    assert_eq!((greedy,ranked,dirty,leaked,lost,early),(0,0,0,0,0,0));
}
