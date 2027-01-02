use crate::model::Model;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::{atomic::{AtomicU64, Ordering}, mpsc::{self, TryRecvError}};
use std::time::{Duration, Instant};

const PULSE: u8 = 5;
const ACK: u8 = 6;
const DONE: u8 = 4;
const CANCEL: u8 = 24;
const REJECT: u8 = 21;
const BLOCK: usize = 12;
const HELLO: &[u8] = b"\x02AIOS.LocalChat/2\x03";
const WAIT: Duration = Duration::from_millis(160);

fn crc(raw: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in raw {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = (c >> 1) ^ (0xedb88320 & 0u32.wrapping_sub(c & 1));
        }
    }
    !c
}
#[derive(PartialEq,Debug)]
enum Request<'a> { Barrier([u8;12]), Ask(&'a str) }

fn parse(line: &[u8], last: u64) -> Option<(u64,Request<'_>)> {
    if !(30..=221).contains(&line.len()) || !line.iter().all(|b| (32..127).contains(b)) {
        return None;
    }
    let s = std::str::from_utf8(line).ok()?;
    let (body, check) = s.rsplit_once(' ')?;
    let checksum = crc(body.as_bytes());
    if format!("{checksum:08x}") != check { return None; }
    let mut fields = body.splitn(3, ' ');
    let op = fields.next()?;
    let number = fields.next()?;
    let id = u64::from_str_radix(number,16).ok()?;
    if id <= last || format!("{id:016x}") != number { return None; }
    let text = fields.next()?;
    match op {
        "B1" if text=="ready" => {
            let mut ack = [0;12];
            ack[0]=0x1c;
            ack[1..9].copy_from_slice(&id.to_be_bytes());
            ack[9..11].copy_from_slice(&(checksum as u16).to_be_bytes());
            ack[11]=0x1d;
            Some((id,Request::Barrier(ack)))
        }
        "N1" | "Q1" if text.len() <= 192 && !text.trim().is_empty() =>
            Some((id,Request::Ask(text))),
        _ => None,
    }
}
fn framed(kind: &str, id: u64, text: &str) -> String {
    let line = format!("{kind} {id:016x} {text}");
    format!("{line} {:08x}\n",crc(line.as_bytes()))
}
struct Out {
    data: String,
    at: usize,
    started: Instant,
}
impl Out {
    fn new(data: String) -> Self { Self { data, at:0, started:Instant::now() } }
    fn write(&mut self, out: &mut impl Write) -> io::Result<()> {
        let end = (self.at + BLOCK).min(self.data.len());
        if self.at==end { return Err(io::Error::other("premature ACK")); }
        out.write_all(&self.data.as_bytes()[self.at..end])?;
        self.at=end;
        Ok(())
    }
}
struct Job(u64, String);
struct Completion(u64, Option<String>);
struct Peer {
    enabled: bool,
    hello: bool,
    last: u64,
    buffer: Vec<u8>,
    sending: Option<Out>,
    question: Option<Instant>,
    pulse: Instant,
}
impl Peer {
    fn new() -> Self {
        Self { enabled:false, hello:false, last:0, buffer:Vec::new(),
            sending:None, question:None, pulse:Instant::now() }
    }
    fn receive(&mut self, raw: &[u8], out: &mut impl Write,
               active: &AtomicU64, jobs: &mpsc::SyncSender<Job>) -> io::Result<()> {
        for &b in raw {
            if b == CANCEL || b == 26 {
                active.store(0,Ordering::Release);
                self.buffer.clear();
                self.sending=None;
                self.question=None;
                self.enabled=false;
                continue;
            }
            if let Some(frame)=&mut self.sending {
                match b {
                    ACK => frame.write(out)?,
                    DONE | REJECT if frame.at == frame.data.len() => {
                        eprintln!("MEOW_DELIVERY seq={} accepted={}",self.last,b==DONE);
                        self.sending=None;
                        self.question=None;
                        active.store(0,Ordering::Release);
                    }
                    _ => return Err(io::Error::other("unexpected reply control")),
                }
                continue;
            }
            if b != b'\n' {
                if self.buffer.len() >= 221 { return Err(io::Error::other("oversize message")); }
                self.buffer.push(b);
                continue;
            }
            let line = std::mem::take(&mut self.buffer);
            if line.is_empty() { continue; }
            if !self.hello && line == HELLO {
                self.hello=true;
                continue;
            }
            if !self.hello || self.question.is_some() { continue; }
            let Some((id,req)) = parse(&line,self.last) else { continue };
            match req {
                Request::Barrier(ack) => {
                    out.write_all(&ack)?;
                    self.enabled=true;
                    self.last=id;
                    self.pulse=Instant::now();
                }
                Request::Ask(text) if self.enabled => {
                    self.last=id;
                    self.question=Some(Instant::now());
                    active.store(id,Ordering::Release);
                    jobs.try_send(Job(id,text.into())).map_err(|_|io::Error::other("worker unavailable"))?;
                }
                _=>{}
            }
        }
        Ok(())
    }
    fn complete(&mut self, done: Completion, out: &mut impl Write) -> io::Result<()> {
        if self.question.is_none() || done.0 != self.last || self.sending.is_some() { return Ok(()); }
        let line = match done.1 {
            Some(text) => framed("R1",done.0,&text),
            None => framed("E1",done.0,"Local inference unavailable"),
        };
        let mut frame=Out::new(line);
        frame.write(out)?;
        self.sending=Some(frame);
        Ok(())
    }
}
pub fn serve(mut io: UnixStream, model: Model<'_>) -> io::Result<()> {
    io.set_read_timeout(Some(Duration::from_millis(16)))?;
    io.set_write_timeout(Some(Duration::from_secs(2)))?;
    let active=AtomicU64::new(0);
    std::thread::scope(|scope| {
        let (jobs, work)=mpsc::sync_channel::<Job>(1);
        let (results, done)=mpsc::channel::<Completion>();
        let current = &active;
        scope.spawn(move || {
            while let Ok(Job(id,text))=work.recv() {
                let started=Instant::now();
                let answer=match model.answer(&text,id,current) {
                    Ok(Some((output,pre,generated)))=>{
                        eprintln!("MEOW_FORWARD seq={} input_tokens={} generated_tokens={} ms={} bytes={} crc={:08x}",
                            id,pre,generated,started.elapsed().as_millis(),output.len(),crc(output.as_bytes()));
                        Some(output)
                    }
                    Ok(None)=>continue,
                    Err(error)=>{eprintln!("MEOW_FORWARD_ERROR {error:?}");None}
                };
                if results.send(Completion(id,answer)).is_err(){break;}
            }
        });
        let mut p=Peer::new();
        let mut buf=[0;256];
        let result=(|| loop {
            match io.read(&mut buf) {
                Ok(0)=>break Ok(()),
                Ok(n)=>p.receive(&buf[..n],&mut io,&active,&jobs)?,
                Err(e) if matches!(e.kind(),io::ErrorKind::TimedOut|io::ErrorKind::WouldBlock|io::ErrorKind::Interrupted)=>{},
                Err(e)=>break Err(e)
            }
            match done.try_recv() {
                Ok(reply)=>p.complete(reply,&mut io)?,
                Err(TryRecvError::Disconnected)=>break Err(io::Error::other("model offline")),
                Err(TryRecvError::Empty)=>{}
            }
            if p.sending.as_ref().is_some_and(|f|f.started.elapsed()>Duration::from_secs(10))
                || p.question.is_some_and(|t|t.elapsed()>Duration::from_secs(80)) {
                break Err(io::Error::other("model or delivery timed out"));
            }
            if p.enabled && p.sending.is_none() && p.pulse.elapsed()>=WAIT {
                io.write_all(&[PULSE])?;
                p.pulse=Instant::now();
            }
        })();
        active.store(0,Ordering::Release);
        drop(jobs);
        result
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_bounds_and_replay() {
        assert_eq!(crc(b"123456789"),0xcbf43926);
        let ask=framed("N1",10,&"x".repeat(192));
        assert!(matches!(parse(ask.trim_end().as_bytes(),9),Some((10, Request::Ask(_)))));
        assert_eq!(parse(ask.trim_end().as_bytes(),10),None);
        let mut wrong=ask.trim_end().as_bytes().to_vec();
        wrong[26]^=1;
        assert_eq!(parse(&wrong,0),None);
        for s in ["", "    ", "no\0", "ré", &"x".repeat(193)] {
            assert_eq!(parse(framed("Q1",2,s).trim_end().as_bytes(),0),None);
        }
        assert_eq!(parse(framed("T1",3,"localtime").trim_end().as_bytes(),0),None);
    }
    #[test]
    fn startup_barrier_and_cancellation() {
        let mut p=Peer::new();
        let mut out=Vec::new();
        let active=AtomicU64::new(0);
        let (tx,rx)=mpsc::sync_channel(1);
        let question=framed("N1",2,"sample input");
        p.receive(question.as_bytes(),&mut out,&active,&tx).unwrap();
        assert!(rx.try_recv().is_err());
        p.receive(HELLO,&mut out,&active,&tx).unwrap();
        p.receive(b"\n",&mut out,&active,&tx).unwrap();
        p.receive(question.as_bytes(),&mut out,&active,&tx).unwrap();
        assert!(rx.try_recv().is_err());
        for b in framed("B1",1,"ready").bytes() {
            p.receive(&[b],&mut out,&active,&tx).unwrap();
        }
        assert_eq!(out.len(),BLOCK);
        assert_eq!(&out[1..9],&1u64.to_be_bytes());
        p.receive(question.as_bytes(),&mut out,&active,&tx).unwrap();
        assert_eq!(rx.try_recv().unwrap().1,"sample input");
        assert_eq!(active.load(Ordering::Acquire),2);
        p.receive(&[CANCEL],&mut out,&active,&tx).unwrap();
        assert_eq!(active.load(Ordering::Acquire),0);
        p.complete(Completion(2,Some("late".into())),&mut out).unwrap();
        assert_eq!(out.len(),BLOCK);
        assert!(!p.enabled);
    }
    #[test]
    fn no_next_fragment_without_ack() {
        for n in 1..=768 {
            let expected=framed("R1",2,&"a".repeat(n));
            let mut sent=vec![];
            let mut frame=Out::new(expected.clone());
            while sent.len()<expected.len() {
                let before=sent.len();
                frame.write(&mut sent).unwrap();
                assert_eq!(sent.len()-before,(expected.len()-before).min(BLOCK));
            }
            assert_eq!(sent,expected.as_bytes());
            assert!(frame.write(&mut sent).is_err());
        }
    }
}
