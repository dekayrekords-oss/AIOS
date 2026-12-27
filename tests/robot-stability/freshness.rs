// Native worker with memory feeds and actual AIOS sample descriptors.
use aios_bus::{header::SampleInfo, latest::Sample};
use std::cell::{Cell, RefCell};

include!("fresh_turns.rs");
include!("arrival.rs");

struct Snapshot;
thread_local! {
    static READING: Cell<(u8,usize,u64,i64,u32)> =
        const { Cell::new((0,ContextSnapshot::BYTES,1,1500,0)) };
}
impl Snapshot {
    fn latest(&self, _: u64, raw: &mut [u8]) -> Result<Sample, ()> {
        let (mode,len,seq,dist,summary_len)=READING.get();
        let f=ContextSnapshot {seq, stamp_ns:12, plant_tick:6, pos_mm:240,
            vel_mm_s:2, obs_dist_mm:dist, veto_count:0, stale_count:0, flags:0,
            summary_len, summary_bytes:[0;160]};
        let mut data=[0; ContextSnapshot::BYTES];
        f.to_bytes(&mut data).unwrap();
        raw[..len].copy_from_slice(&data[..len]);
        let info=SampleInfo {seq:7, stamp_ns:12, len, flags:0, trace_id:38};
        match mode {
            0=>Ok(Sample::Fresh(info)),
            1=>Ok(Sample::Stale{info,age_ns:800_000_000}),
            2=>Ok(Sample::None),
            _=>Err(()),
        }
    }
}
struct RingSubscriber(RefCell<Pipe>);
impl RingSubscriber {
    fn read(&self, out:&mut [u8]) -> Result<Read,()> {
        self.0.borrow_mut().read(out)
    }
}

fn pair(extra:Option<Vec<u8>>,delta:Option<Vec<u8>>) -> Outcome {
    let mut req=Pipe(VecDeque::new());
    if let Some(b)=extra {req.0.push_back(Some(b));}
    req.0.push_back(Some(request(1,&[1,3],2)));
    req.0.push_back(Some(request(2,&[3,2],3)));
    let mut changes=Pipe([Some(change(0)),None].into());
    if let Some(b)=delta {changes.0.push_back(Some(b));}
    changes.0.push_back(Some(change(1)));
    changes.0.push_back(None);
    let mut stats=[u64::MAX;KV_METRIC_WORDS];
    let mut replies=Vec::new();
    let status=native_turns(Snapshot,&mut req,&mut changes,RingPublisher(&mut replies),&mut stats);
    Outcome {status,stats,replies}
}
fn equivalent(a:&Outcome, normal:&Outcome, torn:u64) -> bool {
    let mut stats=normal.stats;
    stats[4]=torn;
    a.status==0 && a.stats==stats && a.replies.len()==2 &&
        a.replies.iter().zip(&normal.replies).all(|(x,r)|
            x.req_id==r.req_id && x.seq_id==r.seq_id && x.trace_id==r.trace_id &&
            x.text==r.text && x.status==RESP_STATUS_DONE && x.tokens_generated==r.tokens_generated)
}

#[test]
fn delivery_lengths_and_freshness() {
    let mut buf=[0u8;4096];
    let loaded=load_context_model(&mut buf).unwrap();
    let cfg=&loaded.cfg;
    assert!(cfg.vocab_size>=4);
    let n=ContextSnapshot::BYTES;
    let read=|mode,len,seq,dist,summary| {
        READING.set((mode,len,seq,dist,summary));
        pin_for(cfg,Snapshot)
    };
    let mut used=[0usize;6];
    let mut fresh=0;
    for k in -32i64..=32 {
        assert_eq!(read(0,n,19,k*500,160),k.unsigned_abs() as usize % cfg.vocab_size);
        fresh+=1;
    }
    assert_eq!(read(3,n,1,1500,0),2);
    assert_eq!(read(0,n,0,1500,0),2);
    let fallback=pair(None,None);
    assert_eq!(fallback.status,0);
    for len in 0..n {
        used[0]+=usize::from(read(0,len,1,1500,0)!=2);
        used[1]+=usize::from(read(1,len,1,1500,0)!=2);
    }
    for k in [0,1,3] {
        used[2]+=usize::from(read(1,n,1,k*500,0)!=2);
        used[3]+=usize::from(!equivalent(&pair(None,None),&fallback,0));
        used[4]+=usize::from(read(2,n,1,k*500,0)!=2);
    }
    for len in [161,162,u32::MAX] {
        used[5]+=usize::from(read(0,n,1,1500,len)!=2);
    }
    assert_eq!(read(0,n,1,1500,0),3);
    let normal=pair(None,None);
    assert_eq!(normal.status,0);
    assert_eq!(normal.stats[..5],[2,1,2,0,0]);
    let mut wrong=[0usize;3];
    let mut trunc=[0usize;3];
    let valid=request(7,&[1,3],2);
    let other=request(99,&[3,2],3);
    for len in 0..LlmRequest::BYTES {
        let broken=other[..len].to_vec();
        let input=|| Pipe([Some(broken.clone()),Some(valid.clone()),None].into());
        let mut incoming=input();
        let one=ordinary(&mut incoming);
        wrong[0]+=usize::from(one.map(|x| x.req_id)!=Some(7));
        let q=RingSubscriber(RefCell::new(input()));
        let mut raw=[0u8;LlmRequest::BYTES];
        let mut seen=Vec::new();
        for _ in 0..2 {
            if let Some(msg)=read_par_request(&q,&mut raw) {seen.push(msg.req_id);}
        }
        wrong[1]+=usize::from(seen!=[7]);
        wrong[2]+=usize::from(!equivalent(&pair(Some(broken),None),&normal,0));
    }
    for len in 0..ContextDelta::BYTES {
        let broken=change(3)[..len].to_vec();
        let input=|| Pipe([Some(change(0)),Some(broken.clone()),Some(change(1)),None].into());
        trunc[0]+=usize::from(ordinary_count(&mut input())!=2);
        trunc[1]+=usize::from(batch_count(&mut input())!=2);
        trunc[2]+=usize::from(!equivalent(&pair(None,Some(broken)),&normal,1));
    }
    assert!(equivalent(&pair(None,None),&normal,0));
    println!("ENVELOPE good={fresh} snapshot={n} invalid_used={used:?} request={} wrong={wrong:?} delta={} wrong_delta={trunc:?}",LlmRequest::BYTES,ContextDelta::BYTES);
    assert_eq!((used,wrong,trunc),([0;6],[0;3],[0;3]));
    println!("ENVELOPE_OK");
}
