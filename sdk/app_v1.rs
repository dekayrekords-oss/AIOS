//! Trusted host adapter. Only transport bytes cross the application boundary.
use aios_text_render::PixelFormat;
use aios_vfs::selected::{Channel,Grant};
use desktop_apps::{app_surface::{band,Window,Event},clients::{Principal,Server},look::Rgb,notes_client::Home,wm::Rect};
use meow_package::{Checked,SDK,UI,EVENTS,READ_SELECTED};
use meow_wire::*;
use vault::Vault;

#[derive(Clone,Copy,PartialEq,Eq,Debug)]
pub enum Fault{Version,Size,Malformed,Denied,Stale,Busy,Unavailable,Closed}
type Answer<T>=Result<T,Fault>;
#[derive(Debug,PartialEq,Eq)]
pub struct Picker(u64,u64);
#[derive(Debug,PartialEq,Eq)]
pub enum Effect{Changed,OpenPicker(Picker),Waiting,Closed}
#[derive(PartialEq,Eq)]
enum Stage{Launch,Idle,Sent(bool),Choosing,Closed}

pub struct Route{
    who:Principal,home:Channel,rights:u32,window:Option<Window>,stage:Stage,seq:u64,
}

impl Route {
    // Called only by the trusted loader with a verified installed package and
    // the matching session. The application cannot supply any of these objects.
    pub fn open(server:&mut Server,who:Principal,home:&Vault,pkg:&Checked<'_>,version:u16,rect:Rect,format:PixelFormat)->Answer<Self>{
        let info=pkg.summary();
        if version!=SDK || info.sdk!=version{return Err(Fault::Version);}
        if info.rights&(UI|EVENTS)!=(UI|EVENTS){return Err(Fault::Denied);}
        let home=home.identity().map_err(|_|Fault::Unavailable)?;
        let mut ep=server.endpoint(who).map_err(|_|Fault::Closed)?;
        let w=Window::open(&mut ep,rect,&info.name,format).map_err(|_|Fault::Unavailable)?;
        Ok(Self{who,home,rights:info.rights,window:Some(w),stage:Stage::Launch,seq:0})
    }
    fn surface(&self)->Answer<&Window>{self.window.as_ref().ok_or(Fault::Closed)}
    pub fn id(&self)->Answer<u64>{Ok(self.surface()?.receipt().window)}
    pub fn stop(&mut self,s:&mut Server){
        self.stage=Stage::Closed;
        if let Some(w)=self.window.take(){
            if let Ok(mut ep)=s.endpoint(self.who){let _=w.close(&mut ep);}
        }
    }
    fn live(&mut self,s:&mut Server)->Answer<bool>{
        let input=self.surface()?.receipt().input;
        if let Ok(q)=s.endpoint(self.who).and_then(|mut e|e.snapshot(input)){
            if q[4]&2==0{return Ok(q[4]&1!=0);}
        }
        self.stop(s);
        Err(Fault::Closed)
    }
    fn send(&mut self,kind:u8,a:u32,b:u32,payload:&[u8])->Answer<Vec<u8>>{
        if payload.len()>LIMIT{return Err(Fault::Size);}
        let seq=self.seq.checked_add(1).ok_or(Fault::Unavailable)?;
        let n=HEADER+payload.len();
        let mut out=vec![0;n];
        out[0]=1;out[2]=kind;
        out[4..8].copy_from_slice(&(n as u32).to_le_bytes());
        out[8..16].copy_from_slice(&self.id()?.to_le_bytes());
        out[16..24].copy_from_slice(&seq.to_le_bytes());
        out[24..28].copy_from_slice(&a.to_le_bytes());
        out[28..32].copy_from_slice(&b.to_le_bytes());
        out[HEADER..].copy_from_slice(payload);
        self.seq=seq;
        self.stage=Stage::Sent(kind==KEY && a==32 && b==0);
        Ok(out)
    }
    pub fn event(&mut self,s:&mut Server)->Answer<Option<Vec<u8>>>{
        self.live(s)?;
        match self.stage{
            Stage::Launch=>{
                let r=self.surface()?.receipt().area;
                return self.send(OPEN,r.w,r.h,&[]).map(Some)
            }
            Stage::Idle=>(),
            _=>return Err(Fault::Busy),
        }
        let mut ep=s.endpoint(self.who).map_err(|_|Fault::Closed)?;
        let (kind,a,b)=match self.window.as_mut().ok_or(Fault::Closed)?.event(&mut ep).map_err(|_|Fault::Unavailable)?{
            Event::None=>return Ok(None),
            Event::Close=>{self.stop(s);return Err(Fault::Closed);}
            Event::Lost=>(LOST,0,0),
            Event::Key(k,m)=>(KEY,k.into(),m.into()),
            Event::Pointer(x,y,b)=>(POINT,u32::from(x)|(u32::from(y)<<16),b.into()),
        };
        self.send(kind,a,b,&[]).map(Some)
    }
    pub fn reply(&mut self,s:&mut Server,packet:&[u8])->Answer<Effect>{
        let focused=self.live(s)?;
        if packet.len()!=HEADER{return Err(Fault::Size);}
        let m=Message::read(packet).map_err(|e|match e{
            Error::Version=>Fault::Version,Error::Size=>Fault::Size,Error::Value=>Fault::Malformed
        })?;
        let Stage::Sent(gesture)=self.stage else{return Err(Fault::Stale)};
        if packet[8..16]!=self.id()?.to_le_bytes() || packet[16..24]!=self.seq.to_le_bytes(){return Err(Fault::Stale);}
        match m.kind(){
            WAIT=>{self.stage=Stage::Idle;Ok(Effect::Waiting)}
            EXIT=>{self.stop(s);Ok(Effect::Closed)}
            CHOOSE=>{
                if !gesture || !focused || self.rights&READ_SELECTED==0{return Err(Fault::Denied);}
                self.stage=Stage::Choosing;
                Ok(Effect::OpenPicker(Picker(self.id()?,self.seq)))
            }
            FILL=>{
                let value=m.a();
                let ink=Rgb::rgb((value>>16)as u8,(value>>8)as u8,value as u8);
                let mut ep=s.endpoint(self.who).map_err(|_|Fault::Closed)?;
                self.surface()?.paint(&mut ep,|canvas|{
                    let (w,h)=(canvas.width(),canvas.height());
                    band(canvas,0,0,w,h,ink);
                }).map_err(|_|Fault::Unavailable)?;
                self.stage=Stage::Idle;
                Ok(Effect::Changed)
            }
            _=>Err(Fault::Malformed),
        }
    }
    // Only trusted chooser completion may call this. A failed selection cannot
    // publish partial content or keep a pending request silently alive.
    pub fn complete(&mut self,s:&mut Server,ticket:&Picker,v:&mut Vault,choice:Option<Grant>)->Answer<Vec<u8>>{
        let focused=self.live(s)?;
        if self.stage!=Stage::Choosing || ticket.0!=self.id()? || ticket.1!=self.seq{return Err(Fault::Stale);}
        if !focused{return Err(Fault::Busy);}
        let input=self.surface()?.receipt().input;
        s.endpoint(self.who).and_then(|mut ep|ep.confirmation_barrier(input)).map_err(|_|Fault::Closed)?;
        self.stage=Stage::Idle;
        let Some(g)=choice else{return self.send(CANCEL,0,0,&[])};
        if v.identity().ok()!=Some(self.home){return Err(Fault::Denied);}
        let (_,data)=v.read(g).map_err(|_|Fault::Denied)?;
        self.send(SELECTED,0,0,&data)
    }
}
