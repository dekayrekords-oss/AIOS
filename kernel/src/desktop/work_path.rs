//! Host-testable path from an opt-in boot directory to the memory desktop.
//! No firmware, controller, timer or framebuffer access inside this library.
#![no_std]
#![forbid(unsafe_code)]
use aios_ps2kbd::{InputAudit,SequencedInput};
use desktop_apps::wm::PixelAllocator;
use work_runtime::{Session,State,Stop};
use work_shell::{W,H};

pub trait Firmware {
    fn select(&mut self,selector:u16);
    fn byte(&mut self)->u8;
}
fn word<const N:usize>(port:&mut impl Firmware)->[u8;N]{
    core::array::from_fn(|_|port.byte())
}
/// Only the standard 64-byte file directory is accepted by this opt-in path.
/// Existing desktop and self-test parsers remain independent.
pub fn requested(port:&mut impl Firmware)->bool{
    matches!(profile(port),Some(Profile::Memory))
}

#[derive(Debug,Clone,Copy,Eq,PartialEq)]
pub enum Profile {Memory,Project([u8;16])}
fn nibble(b:u8)->Option<u8>{
    match b{
        b'0'..=b'9'=>Some(b-b'0'),
        b'a'..=b'f'=>Some(b-b'a'+10),
        _=>None,
    }
}
pub fn profile(port:&mut impl Firmware)->Option<Profile>{
    port.select(0);
    if word::<4>(port)!=*b"QEMU"{return None;}
    port.select(0x19);
    let n=u32::from_be_bytes(word(port)) as usize;
    if !(2..=256).contains(&n){return None;}
    let mut used=[0u16;256];
    let mut desktop=None;
    let mut workspace=None;
    for i in 0..n{
        let size=u32::from_be_bytes(word(port));
        let key=u16::from_be_bytes(word(port));
        if !(0x20..0x4000).contains(&key) || used[..i].contains(&key) ||
            word::<2>(port)!=[0,0]{return None;}
        used[i]=key;
        let field=word::<56>(port);
        let Some(at)=field.iter().position(|c|*c==0) else{return None};
        let name=&field[..at];
        if name.is_empty() || !name.iter().all(u8::is_ascii_graphic) ||
            field[at..].iter().any(|b|*b!=0){return None;}
        match name{
            b"opt/aios.boot"=>if size!=7 || desktop.replace(key).is_some(){return None;},
            b"opt/meow.workspace"=>if !matches!(size,12|43) || workspace.replace((key,size)).is_some(){return None;},
            _ if name.starts_with(b"opt/")=>return None,
            _=>{}
        }
    }
    let (Some(d),Some((w,size)))=(desktop,workspace)else{return None};
    port.select(d);
    if word::<7>(port)!=*b"desktop"{return None;}
    port.select(w);
    if size==12{return (word::<12>(port)==*b"workspace-v1").then_some(Profile::Memory);}
    if word::<11>(port)!=*b"project-v1-"{return None;}
    let mut id=[0u8;16];
    for v in &mut id{
        let hi=nibble(port.byte())?;
        let lo=nibble(port.byte())?;
        *v=(hi<<4)|lo;
    }
    (id!=[0;16]).then_some(Profile::Project(id))
}

#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum Format { Bgr, Rgb }
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub struct Mode{
    pub width:usize,pub height:usize,pub stride:usize,pub bytes:usize,
    pub identity:u64,pub format:Format,
}
pub trait Output{
    // Only the startup owner may provide a private, polled companion.
    #[cfg(feature="startup")]
    fn assistant(&mut self)->Option<&mut dyn work_runtime::AssistantLink>{None}
    fn mode(&self)->Option<Mode>;
    /// The caller must revalidate the same descriptor inside its display lock.
    fn write(&mut self,expected:Mode,x:usize,y:usize,words:&[u32])->usize;
}
#[derive(Clone,Copy)]
pub struct Plane(Mode);
impl Plane{
    pub fn bind(m:Mode)->Option<Self>{
        if !(W..=4096).contains(&m.width) || !(H..=2160).contains(&m.height) ||
            !(m.width..=8192).contains(&m.stride) || m.identity==0 || m.identity%4!=0 ||
            m.bytes<m.stride*m.height*4 || m.identity.checked_add(u64::try_from(m.bytes).ok()?).is_none(){
            return None;
        }
        Some(Self(m))
    }
    pub fn origin(self)->(usize,usize){((self.0.width-W)/2,(self.0.height-H)/2)}
    fn send(self,o:&mut impl Output,x:usize,y:usize,row:&[u32])->bool{
        o.mode()==Some(self.0) && o.write(self.0,x,y,row)==row.len()
    }
    pub fn clear(self,o:&mut impl Output)->bool{
        let dark=[0u32;W];
        for y in 0..self.0.height{
            for x in (0..self.0.width).step_by(W){
                if !self.send(o,x,y,&dark[..W.min(self.0.width-x)]){return false;}
            }
        }
        o.mode()==Some(self.0)
    }
    /// Return the exact desktop count only for a complete, stable transfer.
    /// A stopped partial transfer cannot authorize decisions.
    pub fn transfer(self,o:&mut impl Output,pixels:&[u32])->usize{
        if pixels.len()!=W*H{return 0;}
        let mut scratch=[0u32;W];
        let (x,y)=self.origin();
        for (j,src) in pixels.chunks_exact(W).enumerate(){
            let row=if self.0.format==Format::Bgr{src}else{
                for (dst,&v) in scratch.iter_mut().zip(src){
                    *dst=(v&0xff00_ff00)|((v&0xff)<<16)|((v>>16)&0xff);
                }
                &scratch
            };
            if !self.send(o,x,y+j,row){return 0;}
        }
        if o.mode()==Some(self.0){pixels.len()}else{0}
    }
}

#[derive(Clone,Copy,Debug,Default,PartialEq,Eq)]
pub struct Feed{
    pub keyboard_error:u32,pub prefix_restart:u32,pub release_error:u32,
    pub controller_error:u32,pub protocol_error:u32,pub auxiliary_lost:u32,
    pub mouse_resync:u32,pub mouse_overflow:u32,
}
impl Feed{
    fn valid(self)->bool{
        ![self.keyboard_error,self.prefix_restart,self.release_error,self.controller_error,
          self.protocol_error,self.auxiliary_lost,self.mouse_resync,self.mouse_overflow].contains(&u32::MAX)
    }
}
#[derive(Clone,Copy)]
pub struct Drain{
    pub feed:Feed,pub audit:InputAudit,pub neutral:bool,
}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum Reason { Clock, Loss, Display, Session(Stop), Closed }
type Answer<T>=Result<T,Reason>;
pub struct Path{
    session:Session,plane:Plane,start:u64,hz:u64,last:u64,initial:Feed,
    after:InputAudit,stopped:Option<Reason>,
    idle:bool,
}
impl Path{
    pub fn begin(d:Drain,pixels:&'static dyn PixelAllocator,hz:u64,at:u64,
                 o:&mut impl Output)->Answer<Self>{
        Self::mount(d,pixels,hz,at,o,None)
    }
    pub fn mount(d:Drain,pixels:&'static dyn PixelAllocator,hz:u64,at:u64,
                 o:&mut impl Output,project:Option<work_runtime::Project>)->Answer<Self>{
        if !d.neutral || !d.feed.valid(){return Err(Reason::Loss);}
        if !(1_000_000..=20_000_000_000).contains(&hz){return Err(Reason::Clock);}
        let plane=o.mode().and_then(Plane::bind).ok_or(Reason::Display)?;
        let mut session=match project{
            Some(volume)=>Session::resume(d.audit,pixels,volume),
            None=>Session::start(d.audit,pixels)
        }.map_err(Reason::Session)?;
        if !plane.clear(o){return Err(Reason::Display);}
        session.turn(0,&[],d.audit,|buf|plane.transfer(o,buf)).map_err(Reason::Session)?;
        Ok(Self{session,plane,start:at,hz,last:at,initial:d.feed,after:d.audit,stopped:None,idle:false})
    }
    /// Cut off the desktop before clearing the exact output originally bound.
    /// The caller must isolate the output if a transfer fails.
    pub fn retire(self, o:&mut impl Output)->bool {
        self.session.retire();
        self.plane.clear(o)
    }
    pub fn frames(&self)->u64{self.session.frames()}
    pub fn focus(&self)->Option<work_shell::App>{self.session.focus()}
    pub fn state(&self)->State{self.session.state()}
    pub fn stopped(&self)->Option<Reason>{self.stopped}
    pub fn counter_due(&self)->bool{
        self.idle && self.stopped.is_none() && self.session.counter_due()
    }
    pub fn measure(&mut self,sample:Option<work_shell::gauges::Counters>,o:&mut impl Output)->Answer<bool>{
        if let Some(e)=self.stopped{return Err(e);}
        if !self.counter_due(){return Ok(false);}
        self.idle=false;
        let plane=self.plane;
        if o.mode()!=Some(plane.0){return Err(self.stop(Reason::Display));}
        match self.session.measure(sample,|buf|plane.transfer(o,buf)){
            Ok(ok)=>Ok(ok),
            Err(e)=>Err(self.stop(Reason::Session(e))),
        }
    }
    fn stop(&mut self,r:Reason)->Reason{
        self.session.interrupt();
        self.stopped=Some(r);
        r
    }
    #[cfg(owner_link)]
    pub fn bind_reader(&mut self)->Option<work_runtime::answers::link::Classifier>{
        if self.stopped.is_some(){return None;}
        self.session.bind_reader()
    }

    pub fn poll(&mut self,at:u64,batch:&[SequencedInput],d:Drain,o:&mut impl Output)->Answer<State>{
        self.advance(at,batch,d,o,None)
    }

    #[cfg(owner_link)]
    pub fn poll_observed(&mut self,at:u64,batch:&[SequencedInput],d:Drain,
        o:&mut impl Output,status:Option<&[u8;48]>)->Answer<State>{
        self.advance(at,batch,d,o,status)
    }

    fn advance(&mut self,at:u64,batch:&[SequencedInput],d:Drain,o:&mut impl Output,
        _status:Option<&[u8;48]>)->Answer<State>{
        if let Some(r)=self.stopped{return Err(r);}
        self.idle=false;
        if d.feed!=self.initial{return Err(self.stop(Reason::Loss));}
        if at<self.last{return Err(self.stop(Reason::Clock));}
        self.last=at;
        let ms=((at-self.start) as u128*1000/self.hz as u128) as u64;
        if o.mode()!=Some(self.plane.0){return Err(self.stop(Reason::Display));}
        // A gap between events is not a neutral poll if the decoder has a
        // held key, pending prefix, partial packet or unread upstream data.
        if batch.is_empty() && !d.neutral{
            if d.audit!=self.after{return Err(self.stop(Reason::Loss));}
            #[cfg(not(owner_link))]
            return Ok(self.state());
        }
        #[cfg(all(feature="startup",not(owner_link)))]
        if let Some(link)=o.assistant(){self.session.assistant_tick(ms,link);}
        let plane=self.plane;
        #[cfg(owner_link)]
        let next=self.session.supervised(ms,batch,d.audit,d.neutral,_status,|buf|plane.transfer(o,buf));
        #[cfg(not(owner_link))]
        let next=self.session.turn(ms,batch,d.audit,|buf|plane.transfer(o,buf));
        match next{
            Ok(s)=>{
                self.after=d.audit;
                self.idle=batch.is_empty() && d.neutral && s==State::Ready;
                if s==State::Exited{
                    self.stopped=Some(Reason::Closed);
                    if !plane.clear(o){return Err(self.stop(Reason::Display));}
                }
                Ok(s)
            }
            Err(e)=>Err(self.stop(Reason::Session(e))),
        }
    }
}
