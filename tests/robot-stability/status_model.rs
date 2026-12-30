//! Free isolated host run assembles this next to the exact worker core.
include!("status_core.rs");

use aios_bus::header::{Region, TailRegion};
use aios_bus::m2::*;
use aios_bus::ring::{Publisher, Read, Subscriber};
use aios_gguf::fixture::{status as export, STATUS_BYTES};
use std::cell::Cell;
use std::io::{Read as _, Write as _};

fn request(prompt: &[u8]) -> LlmRequest {
    let mut req = LlmRequest {
        req_id: 0x3_0000_0001,
        trace_id: 0x6_0000_0104,
        max_tokens: 1,
        flags: 0,
        prompt: [0; LlmRequest::PROMPT_BYTES],
        seq_id: 0x5005,
        stop_token: NO_STOP_TOKEN,
    };
    req.set_prompt_text(prompt).unwrap();
    req
}

fn trained() -> Vec<u8> {
    export(&mut [0xa5; STATUS_BYTES]).unwrap().to_vec()
}

fn receive(req: &LlmRequest, file: Option<&[u8]>, chunk: usize, close: bool) -> LlmResponse {
    let mut at = 0;
    let closed = Cell::new(0);
    let resp = status::reply(req, |path| {
        assert_eq!(path, b"/data/STATUS.GGUF");
        file.map(|_| 321)
    }, |handle, buf| {
        assert_eq!(handle, 321);
        let input = file.unwrap();
        let n = chunk.min(input.len() - at).min(buf.len());
        buf[..n].copy_from_slice(&input[at..at+n]);
        at += n;
        Some(n)
    }, |h| {
        assert_eq!(h, 321);
        closed.set(closed.get() + 1);
        close
    }).unwrap();
    assert_eq!(closed.get(), usize::from(file.is_some()));
    assert_eq!((resp.req_id,resp.trace_id,resp.seq_id),(req.req_id,req.trace_id,req.seq_id));
    resp
}

fn refused(r: LlmResponse, why: &[u8]) {
    assert_eq!(r.status, RESP_STATUS_ERROR);
    assert_eq!(r.text(), why);
    assert_eq!((r.tokens_generated,r.chunk_token_count,r.chunk_tokens), (0,0,[0;2]));
}

fn classified(r: LlmResponse, label: &str) {
    assert_eq!(r.status, RESP_STATUS_DONE);
    assert_eq!(r.text(), label.as_bytes());
    assert_eq!(r.tokens_generated, 1);
    assert_eq!((r.prefill_ns,r.decode_ns,r.tok_per_sec_x100), (0,0,0));
}

#[repr(align(4096))]
struct Page<const SIZE: usize>([u8; SIZE]);

// The aligned backing allocations outlive both endpoints. One sender and
// one receiver per topic, using the production schema, flags and slot size.
struct Channel {
    tx: Publisher,
    rx: Subscriber,
    _data: Box<Page<16384>>,
    _tail: Box<Page<4096>>,
}

impl Channel {
    fn new(name: &str) -> Self {
        let cfg = topic_config(name).unwrap();
        let mut data = Box::new(Page([0; 16384]));
        let mut tail = Box::new(Page([0; 4096]));
        assert!(cfg.required_bytes().unwrap() <= data.0.len());
        let d = unsafe { Region::init(data.0.as_mut_ptr(), 16384, cfg) }.unwrap();
        let t = unsafe { TailRegion::init(tail.0.as_mut_ptr(), 4096) }.unwrap();
        Self {
            tx: unsafe { Publisher::new(d, t) }.unwrap(),
            rx: unsafe { Subscriber::new(d, t) }.unwrap(),
            _data: data, _tail: tail,
        }
    }

    fn relay<const N: usize>(&mut self, bytes: [u8; N], trace: u64) -> [u8; N] {
        let mut out = [0xa5; N];
        assert_eq!(self.rx.read(&mut out).unwrap(), Read::Empty);
        let seq = self.tx.publish(&bytes, 7711, trace).unwrap();
        let Read::Sample(received) = self.rx.read(&mut out).unwrap() else { panic!() };
        assert_eq!((received.seq,received.stamp_ns,received.trace_id,received.len),(seq,7711,trace,N));
        assert_eq!(out, bytes);
        assert_eq!(self.rx.read(&mut [0; N]).unwrap(), Read::Empty);
        out
    }
}

#[test]
fn pinned_file_to_real_request_and_reply_rings() {
    let bytes = trained();
    let filename = std::path::Path::new(env!("CARGO_TARGET_DIR"))
        .join(if cfg!(debug_assertions) { "status-checked.gguf" } else { "status-optimized.gguf" });
    {
        let mut out = std::fs::File::create_new(&filename).unwrap();
        out.write_all(&bytes).unwrap();
        out.sync_all().unwrap();
    }
    let mut requests = Channel::new(TOPIC_LLM_REQUEST);
    let mut responses = Channel::new(TOPIC_LLM_RESPONSE);
    let prompts = [
        ("check wake slot status", "timing"),
        ("check lens frame status", "vision"),
        ("check volt battery status", "energy"),
        ("check socket route status", "network"),
    ];
    for i in 0..80 {
        let (prompt, answer) = prompts[i % 4];
        let mut src = request(prompt.as_bytes());
        src.seq_id += i as u32;
        src.req_id += i as u64;
        src.trace_id += 17 * i as u64;
        let mut raw = [0; LlmRequest::BYTES];
        src.to_bytes(&mut raw).unwrap();
        let req = LlmRequest::from_bytes(&requests.relay(raw, src.trace_id)).unwrap();
        let reader = std::cell::RefCell::new(None);
        let resp = status::reply(&req, |path| {
            assert_eq!(path, b"/data/STATUS.GGUF");
            *reader.borrow_mut() = Some(std::fs::File::open(&filename).unwrap());
            Some(7)
        }, |id, dst| {
            assert_eq!(id, 7);
            reader.borrow_mut().as_mut().unwrap().read(dst).ok()
        }, |id| {
            assert_eq!(id, 7);
            reader.borrow_mut().take().is_some()
        }).unwrap();
        assert!(reader.borrow().is_none());
        let mut wire = [0; LlmResponse::BYTES];
        resp.to_bytes(&mut wire).unwrap();
        let decoded = LlmResponse::from_bytes(&responses.relay(wire, req.trace_id)).unwrap();
        assert_eq!((decoded.req_id,decoded.trace_id,decoded.seq_id),(src.req_id,src.trace_id,src.seq_id));
        classified(decoded, answer);
    }
    println!("STATUS_RING requests=80 replies=80 labels=timing,vision,energy,network");
}

#[test]
fn held_out_votes_and_ties() {
    let file = trained();
    let examples = [("miss","timing"),("image","vision"),("charge","energy"),("latency","network")];
    let mut checked = 0;
    for (a, label) in examples {
        for (b, _) in examples {
            for (c, third) in examples {
                let query = format!("SHOW {a} {b} {c} STATUS");
                let r = receive(&request(query.as_bytes()),Some(&file),19,true);
                if a == b || a == c { classified(r, label) }
                else if b == c { classified(r, third) }
                else { refused(r, b"no classification") }
                checked += 1;
            }
        }
    }
    assert_eq!(checked,64);
}

#[test]
fn exact_context_and_file_fragmentation() {
    let file = trained();
    let prompt = "pixel ".repeat(14);
    for chunk in [1, 2, 31, 32, 257, STATUS_BYTES-1, STATUS_BYTES, usize::MAX] {
        classified(receive(&request(prompt.as_bytes()),Some(&file),chunk,true),"vision");
    }
    refused(receive(&request("pixel ".repeat(15).as_bytes()),Some(&file),32,true),b"no classification");
}

#[test]
fn missing_all_truncations_extra_and_demo_refuse() {
    let file = trained();
    let req = request(b"wake");
    let deny = |file| refused(receive(&req,file,4096,true),b"model unavailable");
    deny(None);
    for n in 0..STATUS_BYTES {
        deny(Some(&file[..n]));
    }
    let extra = [&file[..], &[0]].concat();
    deny(Some(&extra));
    let mut other = [0u8; 4096];
    deny(Some(aios_gguf::tiny_gguf(&mut other).unwrap()));
    denied_padded(&req);
    fn denied_padded(req: &LlmRequest) {
        let mut wrong = [0u8; STATUS_BYTES];
        aios_gguf::tiny_gguf(&mut wrong).unwrap();
        refused(receive(req,Some(&wrong),4096,true),b"model unavailable");
    }
}

#[test]
fn no_corrupt_byte_position_falls_back() {
    let mut file = trained();
    let req = request(b"image");
    for i in 0..STATUS_BYTES {
        file[i] ^= 1 << (i % 8);
        refused(receive(&req,Some(&file),4096,true),b"model unavailable");
        file[i] ^= 1 << (i % 8);
    }
    classified(receive(&req,Some(&file),4096,true),"vision");
    println!("STATUS_CORRUPTION truncations=3360 changed_positions=3360");
}

#[test]
fn bad_reader_and_failed_close_refuse() {
    let file = trained();
    let req = request(b"slot");
    refused(receive(&req, Some(&file), 99, false), b"model unavailable");
    for which in 0..4 {
        let mut first = true;
        let closed = Cell::new(0);
        let r = status::reply(&req, |_| Some(11), |_, dst| {
            if first {
                first = false;
                if which == 0 { return None; }
                if which == 1 { return Some(usize::MAX); }
                dst.copy_from_slice(&file);
                return Some(dst.len());
            }
            if which == 2 { None } else { Some(2) }
        }, |id| {
            assert_eq!(id,11);
            closed.set(closed.get()+1);
            true
        }).unwrap();
        assert_eq!(closed.get(),1);
        refused(r,b"model unavailable");
    }
}

#[test]
fn reject_invalid_prompts_flags_and_nonzero_tail() {
    let file = trained();
    let no = |q: LlmRequest| refused(receive(&q,Some(&file),99,true),b"no classification");
    for p in ["","  ","vision","<class>","sensor status","slot frame","battery!","wake new","\0slot","🚀"] {
        no(request(p.as_bytes()));
    }
    no(request(&[0xff]));
    let mut q = request(b"slot");
    q.prompt[191]=3;
    no(q);
    for m in [0,2,u32::MAX] {
        let mut q=request(b"wake");
        q.max_tokens=m;
        no(q);
    }
    let mut q=request(b"wake");
    q.stop_token=1;
    no(q);
    for flag in [REQ_FLAG_STOP_ON_EOS, REQ_FLAG_STREAM, REQ_FLAG_PROMPT_TOKENS, 1 << 15] {
        let mut q=request(b"wake");
        q.flags |= flag;
        no(q);
    }
    let mut q = request(b"wake");
    q.flags = with_prompt_len(0,193).unwrap();
    no(q);
}

#[test]
fn exact_identity_and_bounds() {
    let mut small = [0x77;STATUS_BYTES-1];
    assert!(export(&mut small).is_err());
    assert!(small.iter().all(|&b| b==0x77));
    let mut large = [0x55;STATUS_BYTES+64];
    let file = export(&mut large).unwrap();
    let gguf = aios_gguf::Gguf::parse(file).unwrap();
    let cfg = gguf.config().unwrap();
    cfg.validate().unwrap();
    assert_eq!((cfg.dim,cfg.hidden_dim,cfg.layers,cfg.context_len,cfg.vocab_size),(4,8,1,16,28));
    assert_eq!(file, trained());
    assert!(large[STATUS_BYTES..].iter().all(|&b| b==0x55));
}
