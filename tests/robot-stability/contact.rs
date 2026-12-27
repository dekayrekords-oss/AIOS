//! CPU-only test of the actual local panel and its wire barrier.
extern crate alloc;
#[path = "revision-f/source/kernel/src/bootcfg.rs"]
pub mod bootcfg;
#[path = "revision-f/source/kernel/src/desktop/local_wire.rs"]
pub mod wire;
#[path = "revision-f/source/kernel/src/desktop/assistant.rs"]
pub mod assistant;

use assistant::{Assistant, LocalContact};
use aios_text_render::{glyph_or_fallback, PixelFormat, Surface};
use std::collections::VecDeque;

#[derive(Default)]
struct Loop {
    limit: usize,
    sent: Vec<u8>,
    rx: VecDeque<u8>,
}
impl wire::Port for Loop {
    fn offer(&mut self, v: u8) -> bool {
        if self.sent.len() >= self.limit { return false; }
        self.sent.push(v);
        true
    }
    fn read(&mut self) -> Option<u8> { self.rx.pop_front() }
}

fn answer(seq: u64) -> Vec<u8> {
    let line = format!("B1 {seq:016x} ready");
    let mut out = vec![0x1c];
    out.extend(seq.to_be_bytes());
    out.extend((wire::checksum(line.as_bytes()) as u16).to_be_bytes());
    out.push(0x1d);
    out
}

#[test]
fn link_open_is_not_a_model_probe() {
    use LocalContact::*;
    assert_eq!(LocalContact::observe(false,None,u64::MAX), Checking);
    assert_eq!(LocalContact::observe(false,Some(103),3), Checking);
    for i in 0..128u64 {
        let start = 1000 + i;
        for (elapsed,state) in [(0,Checking),(11_999_999_999,Checking),(12_000_000_000,NoReply),
                                (12_000_000_001,NoReply),(90_000_000_000,NoReply)] {
            assert_eq!(LocalContact::observe(false,Some(start),start+elapsed),state);
            assert_eq!(LocalContact::observe(true,Some(start),start+elapsed),Answered);
        }
    }
    for split in 0..=12 {
        let mut line=Loop::default();
        let mut greeting=wire::Handshake::new();
        line.limit=4;
        assert!(!greeting.tick(&mut line));
        line.limit=4096;
        assert!(greeting.tick(&mut line));
        assert_eq!(&line.sent[..],wire::GREETING);
        let mut barrier=wire::Barrier::new();
        line.rx.extend(answer(101));
        assert!(!barrier.tick(&mut line,1,||101));
        assert!(!barrier.tick(&mut line,2,||panic!()));
        line.rx.extend(answer(100));
        let mut broken=answer(101);
        broken[9]^=1;
        line.rx.extend(broken);
        assert!(!barrier.tick(&mut line,3,||panic!()));
        assert_eq!(LocalContact::observe(barrier.ready(),Some(1),3),Checking);
        let response=answer(101);
        line.rx.extend(&response[..split]);
        assert_eq!(barrier.tick(&mut line,4,||panic!()),split==12);
        line.rx.extend(&response[split..]);
        assert!(barrier.tick(&mut line,5,||panic!()));
        assert_eq!(LocalContact::observe(barrier.ready(),Some(1),5),Answered);
    }
}

#[test]
fn lost_contact_rejects_late_old_reply_then_recovers() {
    let mut b=wire::Barrier::new();
    let mut io=Loop { limit:4096,..Loop::default() };
    let mut seq=0;
    for k in 0..3 {
        for d in 0..2 {
            let now=10+4_000_000_001*k+d;
            assert!(!b.tick(&mut io,now,||{seq+=1;seq}));
        }
        assert_eq!(seq,k+1);
    }
    io.rx.extend(answer(1));
    io.rx.extend(answer(2));
    assert!(!b.tick(&mut io,12_000_000_020,||panic!()));
    assert_eq!(LocalContact::observe(b.ready(),Some(10),12_000_000_020),LocalContact::NoReply);
    io.rx.extend(answer(3));
    assert!(b.tick(&mut io,12_000_000_021,||panic!()));
    let mut c=wire::Channel::new();
    c.begin(0,4,"localtime",40).unwrap();
    let error=c.poll(&mut io,1_000_000_040).expect("expected clock expiry");
    assert!(error.interrupted && error.result.is_err());
    assert!(c.idle());
}

fn shape(p: &mut Assistant, pixels: &mut [u32], cols: usize, fmt: PixelFormat)
    -> (bool,Vec<u16>) {
    let (w,h)=(32+cols*13,24+26*21);
    let mut screen=Surface::new(pixels,w,h,w+7,fmt).unwrap();
    let d=p.render(&mut screen,13,21);
    (d.full,d.rows().to_vec())
}

fn line(pixels:&[u32], cols:usize, row:usize, expected:&str, ink:u32, background:u32, fmt:PixelFormat) {
    let stride=32+cols*13+7;
    for (j,c) in expected.chars().chain(std::iter::repeat(' ')).take(cols).enumerate() {
        let (c,ink)=if row==24 && j>=expected.len() {
            ('-',fmt.pack(80,108,134))
        } else { (c,ink) };
        let glyph=glyph_or_fallback(c);
        for y in 0..16 {
            for x in 0..12 {
                let k=(12+row*21+3+y)*stride + 16 + j*13 + x;
                let color=if glyph[y/2] & (1<<(x/2)) != 0 { ink } else { background };
                assert_eq!(pixels[k],color,"row {row}, column {j}, ({x},{y})");
            }
        }
    }
}

#[test]
fn visible_and_compact_connection_damage() {
    use LocalContact::*;
    for cols in [30,42,48,51,55] {
        for fmt in [PixelFormat::GOP_BGR,PixelFormat::GOP_RGB,PixelFormat::Bgra8888] {
            let stride=32+cols*13+7;
            let h=24+26*21;
            let mut pixels=vec![0xabcdef01;stride*h+11];
            let mut p=Assistant::new(cols,26);
            p.use_local_chat();
            for ch in b"keep this draft" { assert_eq!(p.input_byte(*ch),None); }
            for (i,(state,welcome,ink)) in [
                    (Checking,"  Checking the local chat connection...",fmt.pack(255,215,125)),
                    (NoReply,"  No local reply. Check the chat service.",fmt.pack(255,145,135)),
                    (Answered,"  Local service replied. Ask to test the model.",fmt.pack(120,235,165)),
                    (Checking,"  Checking the local chat connection...",fmt.pack(255,215,125)),
                ].into_iter().enumerate() {
                p.set_contact(state);
                let (full,dirty)=shape(&mut p,&mut pixels,cols,fmt);
                if i==0 { assert!(full); }
                else {
                    assert!(!full);
                    if cols >= 51 { assert_eq!(dirty,[5,24]); }
                    else { assert_eq!(dirty,[24]); }
                }
                if cols>=51 {line(&pixels,cols,5,welcome,ink,fmt.pack(16,24,35),fmt);}
                let (hint,fg)=match state {
                    Checking=>("  Checking local link...",ink),
                    NoReply if cols>=46=>("  No reply. Reopen to start a fresh chat.",ink),
                    NoReply=>("  No reply. Check service.",ink),
                    Answered if cols>=49=>("  Enter sends   Up recalls   PgUp / PgDn scroll  ",fmt.pack(190,205,220)),
                    Answered=>("  Enter sends  ",fmt.pack(190,205,220)),
                };
                line(&pixels,cols,24,hint,fg,fmt.pack(20,33,48),fmt);
                p.set_contact(state);
                assert_eq!(shape(&mut p,&mut pixels,cols,fmt),(false,vec![]));
                assert!(p.messages().is_empty());
                assert_eq!(p.input(),"keep this draft");
                assert!(pixels[stride*h..].iter().all(|&p|p==0xabcdef01));
                for y in 0..h {assert!(pixels[(y+1)*stride-7..(y+1)*stride].iter().all(|&p|p==0xabcdef01));}
            }
        }
    }
}

#[test]
fn transport_loss_does_not_produce_or_erase_a_reply() {
    let mut a=Assistant::new(55,26);
    a.use_local_chat();
    let mut pixels=vec![0u32;800*600];
    for x in 0..2 {
        for ch in b"how fast?" { a.input_byte(*ch); }
        assert_eq!(a.input_byte(b'\r').as_deref(),Some("how fast?"));
        let id=a.last_req_id().unwrap();
        assert_eq!(a.pending(),1);
        a.set_contact(LocalContact::Checking);
        shape(&mut a,&mut pixels,55,PixelFormat::GOP_RGB);
        line(&pixels,55,24,"  Waiting for reply  Esc stops",PixelFormat::GOP_RGB.pack(255,215,125),
             PixelFormat::GOP_RGB.pack(20,33,48),PixelFormat::GOP_RGB);
        if x==0 {
            a.set_contact(LocalContact::NoReply);
            assert!(a.fail_request(id,"Local model channel unavailable"));
            assert!(!a.local_answer(id,"late answer",false));
        } else {
            a.set_contact(LocalContact::Answered);
            assert!(a.local_answer(id,"stationary",false));
            a.set_contact(LocalContact::NoReply);
            assert_eq!(a.reply_text(id),Some("stationary"));
        }
        assert_eq!(a.pending(),0);
    }
    assert_eq!(a.messages().len(),4);
}

#[test]
fn legacy_panel_is_unchanged() {
    let mut p=Assistant::new(55,26);
    let mut pixels=vec![0u32;800*600];
    shape(&mut p,&mut pixels,55,PixelFormat::GOP_BGR);
    let initial=pixels.clone();
    for status in [LocalContact::Checking,LocalContact::Answered,LocalContact::NoReply] {
        p.set_contact(status);
        assert_eq!(shape(&mut p,&mut pixels,55,PixelFormat::GOP_BGR),(false,vec![]));
        assert_eq!(pixels,initial);
    }
}
