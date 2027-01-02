//! Single-owner bridge for QEMU's explicitly provisioned assistant port.
//! No timer waits, UART interrupts, COM1 prompt logging, disk handles, input
//! injection or callable actions. A stale link expires its session permit.
use alloc::string::{String, ToString};
use work_runtime::AssistantLink;
#[path="../../tests/robot-stability/revision-f/source/kernel/src/desktop/local_wire.rs"]
mod wire;
use wire::Port;

/// Dedicated virtual COM2. Only the desktop thread owns it in the local profile.
struct Com2;
impl Com2 {
    const BASE: u16 = 0x2f8;
    fn get(&mut self, offset: u16) -> u8 {
        let val: u8;
        // SAFETY: fixed virtual UART registers, only after explicit opt-in.
        unsafe {
            core::arch::asm!("in al, dx", in("dx") Self::BASE + offset, out("al") val,
            options(nomem, nostack, preserves_flags));
        }
        val
    }
    fn set(&mut self, offset: u16, val: u8) {
        // SAFETY: same port ownership as get. No user-selected addresses.
        unsafe {
            core::arch::asm!("out dx, al", in("dx") Self::BASE + offset, in("al") val,
            options(nomem, nostack, preserves_flags));
        }
    }
    fn prepare(&mut self) -> bool {
        if self.get(5) == 0xff {
            return false;
        }
        self.set(3, 3);
        self.set(1, 0); // no interrupts
        self.set(3, 0x80);
        self.set(0, 1); // divisor 1, 115200 8N1
        self.set(1, 0);
        self.set(3, 3);
        self.set(2, 0xc7); // reset, enable both FIFOs, 14-byte trigger
        self.set(4, 3);
        self.get(5) != 0xff
    }
}
impl Port for Com2 {
    fn offer(&mut self, byte: u8) -> bool {
        let status = self.get(5);
        if status == 0xff || status & 0x20 == 0 {
            return false;
        }
        self.set(0, byte);
        true
    }
    fn read(&mut self) -> Option<u8> {
        let status = self.get(5);
        if status != 0xff && status & 1 != 0 {
            Some(self.get(0))
        } else {
            None
        }
    }
}

// A heartbeat is outside the text alphabet. Binary barrier replies are
// handled by the unfiltered port. A pulse cannot itself open the barrier.
struct Live<'a> {
    io: &'a mut Com2,
    pulse: bool,
}
impl Port for Live<'_> {
    fn offer(&mut self, byte: u8) -> bool { self.io.offer(byte) }
    fn read(&mut self) -> Option<u8> {
        let byte = self.io.read()?;
        if byte == 5 {
            self.pulse = true;
            None
        } else {
            Some(byte)
        }
    }
}

pub(super) struct Link {
    io: Com2,
    hello: wire::Handshake,
    barrier: wire::Barrier,
    control: wire::Control,
    chat: wire::Channel,
    sequence: u64,
    sample: u64,
    now: u64,
    seen: Option<u64>,
    request: Option<u64>,
    answer: Option<(u64,Result<String,()>)>,
}
impl Link {
    pub(super) fn connect() -> Option<Self> {
        let mut io = Com2;
        if !wire::requested(&mut crate::bootcfg::IoPort) || !io.prepare() { return None; }
        Some(Self {
            io, hello: wire::Handshake::new(), barrier: wire::Barrier::new(),
            control: wire::Control::new(), chat: wire::Channel::new(),
            sequence: 0, sample: 0, now: 0, seen: None, request: None, answer: None,
        })
    }
    fn reset(&mut self) {
        self.request=None;
        self.answer=None;
        self.chat.stop_question();
        self.control.enqueue(wire::CANCEL);
        self.barrier=wire::Barrier::new();
    }
    pub(super) fn close(&mut self) {
        self.reset();
        self.control.flush(&mut self.io);
        self.seen=None;
    }
    fn poll(&mut self, now_ms: u64) -> bool {
        let ns=now_ms.saturating_mul(1_000_000).max(1);
        if !self.control.flush(&mut self.io) || !self.hello.tick(&mut self.io) { return false; }
        if self.sequence==u64::MAX { return false; }
        let seq=&mut self.sequence;
        if !self.barrier.tick(&mut self.io,ns,||{*seq+=1; *seq}) {return false;}
        let mut live=Live{io:&mut self.io,pulse:false};
        if self.chat.idle() {
            for _ in 0..16 { if live.read().is_none(){break;} }
        } else if let Some(d)=self.chat.poll(&mut live,ns) {
            if let Some(cmd)=d.deferred { self.control.enqueue(cmd); }
            if d.interrupted {
                self.barrier=wire::Barrier::new();
            }
            if !d.preview && self.request==Some(d.req) {
                let result=d.result.map(ToString::to_string).map_err(|_|());
                if let Ok(text)=&result {
                    crate::kprintln!("[MEOW AI] REPLY id={} bytes={} crc={:08x}",
                        d.req,text.len(),wire::checksum(text.as_bytes()));
                } else {
                    crate::kprintln!("[MEOW AI] ERROR id={}", d.req);
                }
                self.answer=Some((d.req,result));
                self.request=None;
            }
        }
        live.pulse
    }
}
impl AssistantLink for Link {
    fn health(&mut self, now_ms:u64) -> Option<[u8;48]> {
        if now_ms<self.now || self.seen.is_some_and(|t|now_ms.saturating_sub(t)>1000) {
            self.seen=None;
            self.reset();
            crate::kprintln!("[MEOW AI] OFFLINE");
        }
        self.now=now_ms;
        if !self.poll(now_ms) {return None;}
        if self.seen.is_none() {crate::kprintln!("[MEOW AI] ONLINE");}
        self.seen=Some(now_ms);
        self.sample=self.sample.checked_add(1)?;
        // Only liveness is supplied by the peer. The normal desktop obtains
        // resource counters from the kernel independently of these samples.
        let mut report=[0;48];
        report[..4].copy_from_slice(b"AIP1");
        report[4..12].copy_from_slice(&self.sample.to_le_bytes());
        report[12..20].copy_from_slice(&now_ms.to_le_bytes());
        Some(report)
    }
    fn submit(&mut self,id:u64,text:&str) -> bool {
        if self.seen.is_none() || !self.barrier.ready() || self.request.is_some()
            || self.answer.is_some() || id==0 { return false; }
        let Some(seq)=self.sequence.checked_add(1) else{return false};
        if self.chat.begin(id,seq,text,self.now.saturating_mul(1_000_000).max(1)).is_err() {
            return false;
        }
        self.sequence=seq;
        self.request=Some(id);
        crate::kprintln!("[MEOW AI] SEND id={} seq={} bytes={}",id,seq,text.len());
        true
    }
    fn take(&mut self)->Option<(u64,Result<String,()>)> {self.answer.take()}
    fn cancel(&mut self,id:u64) {
        if self.request==Some(id) || self.answer.as_ref().is_some_and(|a|a.0==id) {
            self.reset();
            crate::kprintln!("[MEOW AI] CANCEL id={}",id);
        }
    }
}
