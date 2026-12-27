//! Runner-only two-observation GGUF benchmark, with no control path.
use std::cell::RefCell;
use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use aios_bus::m2::{LlmRequest, LlmResponse, NO_STOP_TOKEN, REQ_FLAG_PROMPT_TOKENS, REQ_FLAG_STOP_ON_EOS};
use aios_gguf::gguf::{DEFAULT_ALIGNMENT, TYPE_ARRAY, TYPE_F32, TYPE_STRING, TYPE_U32};
use aios_gguf::model::{argmax, build_rope, prompt_capacity};
use aios_gguf::par::{stop_after, Stop};
use aios_gguf::{forward, CpuCaps, Error, Gguf, KvCache, ModelConfig, ScratchLayout, Zone};

thread_local! {
    static DISK: RefCell<(Vec<u8>, usize, bool)> = const { RefCell::new((Vec::new(), 0, false)) };
}

fn file_open(path: &[u8]) -> Option<u64> {
    assert_eq!(path, MODEL_FILE);
    DISK.with(|d| { let mut f = d.borrow_mut(); assert!(!f.2); f.1 = 0; f.2 = true; });
    Some(7)
}
fn file_read(handle: u64, dst: &mut [u8]) -> Option<usize> {
    assert_eq!(handle, 7);
    DISK.with(|d| {
        let mut f = d.borrow_mut();
        assert!(f.2);
        let n = (f.0.len() - f.1).min(dst.len()).min(3001);
        dst[..n].copy_from_slice(&f.0[f.1..f.1+n]);
        f.1 += n;
        Some(n)
    })
}
fn handle_close(handle: u64) -> isize {
    assert_eq!(handle, 7);
    DISK.with(|d| { let mut f = d.borrow_mut(); assert!(f.2); f.2 = false; });
    0
}
fn clock_ns() -> u64 {
    static T: AtomicU64 = AtomicU64::new(1000);
    T.fetch_add(13, Ordering::Relaxed)
}
fn yield_() {}
include!("selected_disk.rs");

fn string(dst: &mut Vec<u8>, s: &str) {
    dst.extend((s.len() as u64).to_le_bytes());
    dst.extend(s.as_bytes());
}
fn field(dst: &mut Vec<u8>, name: &str, ty: u32) {
    string(dst, name);
    dst.extend(ty.to_le_bytes());
}
fn align(dst: &mut Vec<u8>) {
    let a = DEFAULT_ALIGNMENT as usize;
    dst.resize(dst.len().div_ceil(a) * a, 0);
}

fn file(attend: bool, faulty: bool) -> Vec<u8> {
    let (width,hidden)=(4usize,128usize);
    let dim = 2 * width;
    let mut buf = Vec::with_capacity(MODEL_FILE_BYTES);
    buf.extend(b"GGUF");
    buf.extend(aios_gguf::GGUF_VERSION.to_le_bytes());
    buf.extend(12u64.to_le_bytes());
    buf.extend(15u64.to_le_bytes());
    for (key, text) in [("general.architecture", "llama"), ("general.name", "matrix")] {
        field(&mut buf, key, TYPE_STRING);
        string(&mut buf, text);
    }
    for (k, v) in [
        ("general.alignment", DEFAULT_ALIGNMENT as usize),
        ("llama.dimension", dim), ("llama.feed_forward_length", hidden),
        ("llama.block_count", 1), ("llama.attention.head_count", 2),
        ("llama.attention.head_count_kv", 1), ("llama.vocab_size", 64),
        ("llama.context_length", 16), ("tokenizer.ggml.bos_token_id", 1),
        ("tokenizer.ggml.eos_token_id", 2),
    ] {
        field(&mut buf, k, TYPE_U32);
        buf.extend((v as u32).to_le_bytes());
    }
    for (k, v) in [("llama.rope.freq_base", 10_000f32),
                   ("llama.attention.layer_norm_rms_epsilon", 1e-5)] {
        field(&mut buf, k, TYPE_F32);
        buf.extend(v.to_le_bytes());
    }
    field(&mut buf, "tokenizer.ggml.tokens", TYPE_ARRAY);
    buf.extend(TYPE_STRING.to_le_bytes());
    buf.extend(64u64.to_le_bytes());
    for i in 0..=60 { string(&mut buf, &format!("p{i}")); }
    for token in ["left","same","right"] { string(&mut buf,token); }
    let mut data = Vec::new();
    for (name, cols, rows) in [
        ("token_embd.weight", dim, 64),
        ("blk.0.attn_norm.weight", dim, 0),
        ("blk.0.attn_q.weight", dim, dim),
        ("blk.0.attn_k.weight", dim, width),
        ("blk.0.attn_v.weight", dim, width),
        ("blk.0.attn_output.weight", dim, dim),
        ("blk.0.ffn_norm.weight", dim, 0),
        ("blk.0.ffn_gate.weight", dim, hidden),
        ("blk.0.ffn_up.weight", dim, hidden),
        ("blk.0.ffn_down.weight", hidden, dim),
        ("output_norm.weight", dim, 0),
        ("output.weight", dim, 64),
    ] {
        align(&mut data);
        string(&mut buf, name);
        buf.extend((if rows == 0 { 1u32 } else { 2u32 }).to_le_bytes());
        buf.extend((cols as u64).to_le_bytes());
        if rows > 0 { buf.extend((rows as u64).to_le_bytes()); }
        buf.extend(0u32.to_le_bytes());
        buf.extend((data.len() as u64).to_le_bytes());
        let start = data.len();
        data.resize(start + cols * rows.max(1) * 4, 0);
        let mut put=|row:usize, col:usize, v:f32| {
            assert!(row<rows.max(1) && col<cols);
            let at=start+(row*cols+col)*4;
            data[at..at+4].copy_from_slice(&v.to_le_bytes());
        };
        match name {
            "token_embd.weight" => {
                // Keep the same squared length (8) for every position.
                for p in 0..=60 {
                    let x=(p as f32-30.0)/32.0;
                    put(p,0,x);
                    put(p,1,1.);
                    put(p,2,(7.-x*x).sqrt());
                }
            }
            "blk.0.attn_v.weight" if attend => put(0,0,1.),
            // Equal attention over a zero context row and two position
            // embeddings. Subtract half their sum from the later residual.
            "blk.0.attn_output.weight" => put(0,0,-1.5),
            "output.weight" => {
                put(61,0,-1.);
                put(62,1,if faulty {f32::INFINITY} else {1./128.});
                put(63,0,1.);
            }
            _ if rows==0 => {for i in 0..cols {put(0,i,1.);}}
            _ => {}
        }
    }
    align(&mut buf);
    buf.extend(data);
    assert!(buf.len() <= MODEL_FILE_BYTES);
    buf.resize(MODEL_FILE_BYTES, 0);
    buf
}

fn open<'a>(buf:&'a mut [u8], attention:bool, bad:bool)->Loaded<'a> {
    DISK.with(|f| *f.borrow_mut()=(file(attention,bad),0,false));
    let model=load_disk_model(buf).unwrap();
    DISK.with(|f|{let disk=f.borrow();assert_eq!((disk.1,disk.2),(MODEL_FILE_BYTES,false));});
    model
}

// Only the quantized positions enter the prompt. Request numbers are
// transport metadata. There is no current velocity or target label.
fn infer(model:&Loaded<'_>,n:u64,a:u32,b:u32)->&'static str {
    assert!(n>0 && n<=u32::MAX as u64 && a<=60 && b<=60);
    let mut q=LlmRequest { req_id:n,trace_id:n+1_000_000,seq_id:n as u32,max_tokens:1,
        flags:0,prompt:[0;192],stop_token:NO_STOP_TOKEN };
    q.set_prompt_tokens(&[a,b]).unwrap();
    let result=generate(model,&q,0,false,false).unwrap();
    let mut wire=[0;LlmResponse::BYTES];
    result.0.to_bytes(&mut wire).unwrap();
    let r=LlmResponse::from_bytes(&wire).unwrap();
    assert_eq!((r.req_id,r.trace_id,r.seq_id),(n,q.trace_id,q.seq_id));
    if result.6!=0 {
        assert_eq!((result.6,r.status,r.tokens_generated),(1,aios_bus::m2::RESP_STATUS_ERROR,0));
        assert_eq!(r.text(),b"Invalid model output.");
        return "invalid";
    }
    assert_eq!((r.status,r.tokens_generated),(aios_bus::m2::RESP_STATUS_DONE,1));
    match r.text() {
        b"left"=>"left", b"same"=>"same", b"right"=>"right",
        _=>panic!("unexpected decision"),
    }
}

fn verify(model:&Loaded<'_>,broken:&Loaded<'_>) {
    let mut compare=vec![0;MODEL_FILE_BYTES];
    let disabled=open(&mut compare,false,false);
    let mut counts=[0usize;3];
    let (mut removed,mut bad,mut cases)=(0,0,0);
    for a in 0..=60 {
        for b in 0..=60 {
            cases+=1;
            let (index,reference)=if b<a {(0,"left")} else if a==b {(1,"same")} else {(2,"right")};
            let actual=infer(model,cases,a,b);
            assert_eq!(actual,reference,"position pair {a} -> {b}");
            counts[index]+=1;
            removed+=usize::from(infer(&disabled,cases,a,b)!=reference);
            if (a+b)%7==0 {
                assert_eq!(infer(broken,cases,a,b),"invalid");
                assert_eq!(infer(model,cases,a,b),reference);
                bad+=1;
            }
        }
    }
    assert_eq!(counts,[1830,61,1830]);
    assert!(removed>900 && bad>500);
    println!("ATTENTION pairs={cases} correct={counts:?} missed_without_values={removed} numeric_recovered={bad}");
}

fn main() {
    let mut a=vec![0;MODEL_FILE_BYTES];
    let mut b=vec![0;MODEL_FILE_BYTES];
    let model=open(&mut a,true,false);
    let broken=open(&mut b,true,true);
    let mode=std::env::args().nth(1).unwrap();
    assert_eq!(std::env::args().count(),2);
    if mode=="verify" {verify(&model,&broken);return;}
    assert_eq!(mode,"sample");
    let mut last=0;
    let mut out=io::stdout().lock();
    writeln!(out,"ATTENTION_READY").unwrap();
    out.flush().unwrap();
    for line in io::stdin().lock().lines() {
        let line=line.unwrap();
        assert!(line.len()<64);
        let mut words=line.split_ascii_whitespace();
        let id:u64=words.next().unwrap().parse().unwrap();
        let a=words.next().unwrap().parse().unwrap();
        let b=words.next().unwrap().parse().unwrap();
        let tag=words.next().unwrap();
        assert!(words.next().is_none() && id==last+1 && id<=100000);
        last=id;
        let weights=match tag {"ok"=>&model,"bad"=>&broken,_=>panic!("unexpected input")};
        let label=infer(weights,id,a,b);
        writeln!(out,"{id} {label}").unwrap();
        out.flush().unwrap();
    }
    assert!(last>0);
}
