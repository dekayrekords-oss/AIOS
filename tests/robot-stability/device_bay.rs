//! P05 small device protocols with no device or OS entry points.
use desktop_apps::notes_client::{SHIFT,CTRL,HOME,END,LEFT,RIGHT,UP,DOWN};
use work_shell::{Input,W,H,ALT};
use std::sync::Arc;
use publication::{Disk,Loss,Options,Document,MAX};

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Fault{Denied,Busy,Full,Stale,Unknown,Changed,Offline}
pub type R<T>=Result<T,Fault>;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Report{Keys([u8;8]),Mouse([u8;3])}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Delivery{Input(Input),Quiet,Reset}
impl Delivery{
    pub fn event(self)->Option<Input>{
        match self{Self::Input(x)=>Some(x),Self::Quiet=>None,Self::Reset=>Some(Input::Disconnect)}
    }
}
const HOLD:u64=250;
pub struct Seat{
    serial:u64,clock:u64,active:bool,keys:[u8;6],mods:u8,buttons:u8,armed:u8,
    last_key:u64,last_pointer:u64,x:i32,y:i32,
}
fn code(u:u8,shift:bool)->Option<u16>{
    let key=match u{
        4..=29=>((if shift{b'A'}else{b'a'})+u-4).into(),
        30..=39=>(if shift{b"!@#$%^&*()"[(u-30)as usize]}else{b"1234567890"[(u-30)as usize]}).into(),
        40=>13,41=>27,42=>8,43=>9,44=>32,74=>HOME,76=>127,77=>END,
        79=>RIGHT,80=>LEFT,81=>DOWN,82=>UP,_=>return None,
    };
    Some(key)
}
impl Seat{
    pub fn start(consented:bool)->R<Self>{
        if !consented{return Err(Fault::Denied);}
        Ok(Self{serial:0,clock:0,active:true,keys:[0;6],mods:0,buttons:0,armed:0,
                last_key:0,last_pointer:0,x:0,y:0})
    }
    fn lost(&mut self)->Delivery{
        self.armed=0;self.keys.fill(0);self.mods=0;self.buttons=0;
        Delivery::Reset
    }
    pub fn detach(&mut self)->Delivery{self.active=false;self.lost()}
    pub fn armed(&self)->bool{self.active && self.armed==3}
    pub fn tick(&mut self,ms:u64)->Delivery{
        if !self.active{return Delivery::Quiet;}
        if ms<self.clock{return self.detach();}
        self.clock=ms;
        if (self.keys!=[0;6] || self.mods!=0) && ms-self.last_key>=HOLD ||
            self.buttons!=0 && ms-self.last_pointer>=HOLD{return self.lost();}
        Delivery::Quiet
    }
    // One monotonically increasing number on the trusted merged input stream.
    pub fn observe(&mut self,seq:u64,ms:u64,r:Report)->Delivery{
        if !self.active{return Delivery::Quiet;}
        if seq<=self.serial{return self.lost();}
        let in_order=seq==self.serial+1;
        self.serial=seq;
        if self.tick(ms)==Delivery::Reset || !in_order{return self.lost();}
        if !self.armed(){
            let (bit,idle)=match r{Report::Keys(q)=>(1,q==[0;8]),Report::Mouse(q)=>(2,q==[0;3])};
            if idle{self.armed|=bit;}else{self.armed&=!bit;}
            return Delivery::Quiet;
        }
        match r{
            Report::Keys(q)=>{
                if q[1]!=0 || q[0]&0x88!=0{return self.lost();}
                let mut next=[0;6];next.copy_from_slice(&q[2..]);
                let mods=u8::from(q[0]&0x11!=0)*CTRL | u8::from(q[0]&0x22!=0)*SHIFT | u8::from(q[0]&0x44!=0)*ALT;
                let mut event=None;
                for (i,&k) in next.iter().enumerate(){
                    if k==0{continue;}
                    let Some(v)=code(k,mods&SHIFT!=0)else{return self.lost()};
                    if next[..i].contains(&k){return self.lost();}
                    if !self.keys.contains(&k) && event.replace(Input::Press(v,mods)).is_some(){return self.lost();}
                }
                self.keys=next;self.mods=mods;self.last_key=ms;
                event.map_or(Delivery::Quiet,Delivery::Input)
            }
            Report::Mouse([button,dx,dy])=>{
                if button>1{return self.lost();}
                self.buttons=button;self.last_pointer=ms;
                self.x=(self.x+dx as i8 as i32).clamp(0,W as i32-1);
                self.y=(self.y+dy as i8 as i32).clamp(0,H as i32-1);
                Delivery::Input(Input::Pointer(self.x,self.y,button==1))
            }
        }
    }
}

pub const FRAMES:usize=64;
pub type Block=[[i16;2];FRAMES];
pub const SILENCE:Block=[[0;2];FRAMES];
#[derive(Debug)]
pub struct Port{key:Arc<()>,id:usize}
struct Stream{key:Arc<()>,owner:u64,gain:u16,buffer:Option<Block>}
pub struct Mixer{out:[Option<Stream>;2],mic:Option<Stream>,input:bool,muted:bool,online:bool}
impl Mixer{
    pub fn connect(synthetic_capture:bool)->Self{
        Self{out:[None,None],mic:None,input:synthetic_capture,muted:true,online:true}
    }
    pub fn request(&mut self,owner:u64,capture:bool,allowed:bool,gain:u16)->R<Port>{
        if !self.online{return Err(Fault::Offline);}
        if owner==0 || !allowed || gain>256 || capture && !self.input{return Err(Fault::Denied);}
        let key=Arc::new(());
        let stream=Stream{key:key.clone(),owner,gain,buffer:None};
        if capture{
            if self.mic.is_some(){return Err(Fault::Busy);}
            self.mic=Some(stream);return Ok(Port{key,id:2});
        }
        if self.out.iter().flatten().any(|s|s.owner==owner){return Err(Fault::Busy);}
        let id=self.out.iter().position(Option::is_none).ok_or(Fault::Full)?;
        self.out[id]=Some(stream);
        Ok(Port{key,id})
    }
    fn stream(&mut self,p:&Port,owner:u64)->R<&mut Option<Stream>>{
        let slot=if p.id==2{&mut self.mic}else{&mut self.out[p.id]};
        if !slot.as_ref().is_some_and(|s|s.owner==owner&&Arc::ptr_eq(&s.key,&p.key)){return Err(Fault::Stale);}
        Ok(slot)
    }
    pub fn play(&mut self,p:&Port,owner:u64,frame:&Block)->R<()>{
        if p.id>=2{return Err(Fault::Denied);}
        if self.muted{return Err(Fault::Denied);}
        let s=self.stream(p,owner)?.as_mut().ok_or(Fault::Stale)?;
        if s.buffer.is_some(){return Err(Fault::Full);}
        s.buffer=Some(*frame);
        Ok(())
    }
    pub fn capture(&mut self,p:&Port,owner:u64,sample:&Block)->R<Block>{
        if p.id!=2{return Err(Fault::Denied);}
        self.stream(p,owner)?;
        Ok(*sample)
    }
    pub fn mix(&mut self)->Block{
        if self.muted || !self.online{return SILENCE;}
        let mut accumulator=[[0i32;2];FRAMES];
        for s in self.out.iter_mut().flatten(){
            if let Some(packet)=s.buffer.take(){
                for (dst,src) in accumulator.iter_mut().zip(packet){
                    for i in 0..2{dst[i]+=i32::from(src[i])*i32::from(s.gain)/256;}
                }
            }
        }
        accumulator.map(|p|p.map(|v|v.clamp(i16::MIN.into(),i16::MAX.into()) as i16))
    }
    pub fn mute(&mut self,muted:bool){
        self.muted=!self.online||muted;
        if self.muted{for s in self.out.iter_mut().flatten(){s.buffer=None;}}
    }
    pub fn revoke(&mut self,p:&Port,owner:u64)->R<()>{*self.stream(p,owner)?=None;Ok(())}
    pub fn disconnect(&mut self){self.mute(true);self.online=false;self.out=[None,None];self.mic=None;}
    pub fn quiet(&self)->bool{self.muted && self.mic.is_none() && self.out.iter().all(Option::is_none)}
}

// One disk image, one pending transaction per bay. The supervisor holds the media.
pub struct Media{key:Arc<()>,stable:Vec<u8>}
#[derive(Debug)]
pub struct Access{token:Arc<()>}
struct Mounted{owner:u64,disk:Arc<()>,token:Arc<()>}
struct Work{owner:u64,disk:Arc<()>,prior:Document,bytes:Vec<u8>,tx:u64}
pub struct Bay{mount:Option<Mounted>,pending:Option<Work>,steps:usize}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum DeliveryState{Committed,Recovered}
impl Media{
    pub fn seeded(bytes:&[u8])->R<Self>{
        if bytes.len()>MAX{return Err(Fault::Full);}
        Ok(Self{key:Arc::new(()),stable:Disk::format(Some(bytes)).stable().to_vec()})
    }
    pub fn snapshot(&self)->&[u8]{&self.stable}
    pub fn inspect(&self)->R<Document>{
        Disk::from_stable(&self.stable).recover().map_err(|_|Fault::Changed)
    }
}
impl Bay{
    pub fn empty()->Self{Self{mount:None,pending:None,steps:0}}
    pub fn pending(&self)->bool{self.pending.is_some()}
    pub fn mounted(&self)->bool{self.mount.is_some()}
    pub fn last_steps(&self)->usize{self.steps}
    pub fn attach(&mut self,m:&Media,owner:u64,consent:bool)->R<Access>{
        if self.mounted(){return Err(Fault::Busy);}
        if owner==0||!consent{return Err(Fault::Denied);}
        if self.pending.as_ref().is_some_and(|w|w.owner!=owner||!Arc::ptr_eq(&m.key,&w.disk)){return Err(Fault::Changed);}
        m.inspect()?;
        let grant=Access{token:Arc::new(())};
        self.mount=Some(Mounted{owner,disk:m.key.clone(),token:grant.token.clone()});
        Ok(grant)
    }
    pub fn remove(&mut self){self.mount=None;}
    fn check(&self,m:&Media,a:&Access,owner:u64)->R<()>{
        let s=self.mount.as_ref().ok_or(Fault::Offline)?;
        if !Arc::ptr_eq(&a.token,&s.token)||!Arc::ptr_eq(&m.key,&s.disk)||s.owner!=owner{return Err(Fault::Stale);}
        Ok(())
    }
    pub fn stage(&mut self,m:&Media,a:&Access,owner:u64,data:&[u8])->R<u64>{
        self.check(m,a,owner)?;
        if self.pending(){return Err(Fault::Busy);}
        if data.len()>MAX{return Err(Fault::Full);}
        let prior=m.inspect()?;
        let tx=prior.tx.checked_add(1).ok_or(Fault::Full)?;
        self.pending=Some(Work{owner,disk:m.key.clone(),prior,bytes:data.to_vec(),tx});
        Ok(tx)
    }
    // Explicit supervisor call, never a background retry. At a disconnect
    // the in-memory intent is retained; a new approval and remount are required.
    pub fn flush(&mut self,m:&mut Media,a:&Access,owner:u64,cut:Option<(usize,Loss)>)->R<DeliveryState>{
        self.check(m,a,owner)?;
        let w=self.pending.as_ref().ok_or(Fault::Stale)?;
        let mut d=Disk::from_stable(&m.stable);
        self.steps=0;
        let current=d.recover().map_err(|_|Fault::Changed)?;
        if d.reconcile(w.tx,&w.bytes).map_err(|_|Fault::Changed)?{
            self.pending=None;
            return Ok(DeliveryState::Recovered);
        }
        if current!=w.prior{return Err(Fault::Changed);}
        let t=d.token().map_err(|_|Fault::Changed)?;
        d.history.clear();
        if let Some((step,fail))=cut{d.arm(step,fail);}
        let result=d.commit(t,w.tx,&w.bytes,Options::default());
        self.steps=d.history.len();
        m.stable.copy_from_slice(d.stable());
        if result.as_ref().is_ok_and(|doc|doc.tx==w.tx&&doc.data.as_deref()==Some(&w.bytes[..])) &&
            m.inspect().is_ok_and(|doc|doc.tx==w.tx&&doc.data.as_deref()==Some(&w.bytes[..])){
            self.pending=None;
            Ok(DeliveryState::Committed)
        }else{
            self.remove();Err(Fault::Unknown)
        }
    }
    // An uncertain transfer is never reported successful on abandonment.
    pub fn discard_intent(&mut self)->bool{
        self.remove();
        if let Some(mut w)=self.pending.take(){w.bytes.fill(0);true}else{false}
    }
}
