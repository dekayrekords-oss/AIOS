//! Host-side presenter using the kernel software transfer and GPU ledger.
//! All addresses in this module except the one temporary Vec borrow are labels.
#![no_std]
extern crate alloc;
#[path="../../kernel/src/graphics/framebuffer.rs"]pub mod framebuffer;
#[path="../../kernel/src/graphics/fallback.rs"]pub mod fallback;
#[path="../../kernel/src/graphics/surface.rs"]pub mod surface;
#[path="../../kernel/src/gpu/ledger.rs"]pub mod ledger;

use alloc::{sync::Arc,vec,vec::Vec};
use framebuffer::{FramebufferDescriptor as Desc,PixelFormat as F};
use ledger::{DeviceLedger,DMEM_UNIT_BYTES as MIB};
use surface::{FramebufferSurface,Color};
const GUARD:usize=16;
const PAD:u32=0xe4110bad;
const FENCE_MS:u64=16;
const BASE:u64=0x2000_0000;
const DOMAIN:u64=3;
#[derive(Debug,PartialEq,Eq,Clone,Copy)]
pub enum Error{Mode,Size,Stale,Busy,Clock,Stopped,Invariant}
pub type Answer<T>=Result<T,Error>;
#[derive(Debug,PartialEq,Eq,Clone,Copy)]
pub enum Via{Software,Simulated,InvalidMap,Unavailable,Fault,Timeout,Reset,Corrupt,Quarantined}
#[derive(Debug,PartialEq,Eq,Clone,Copy)]
pub enum Profile{Desktop,Diagnostics,Unsupported}
#[derive(Debug,PartialEq,Eq,Clone,Copy)]
pub enum Completion{Signal,DeviceError,WrongBytes}
#[derive(Debug,Clone,Copy)]
pub struct Mode{pub w:usize,pub h:usize,pub pitch:usize,pub format:F}
impl Mode{
    pub fn profile(self)->Profile{
        if self.valid().is_err(){return Profile::Unsupported;}
        if self.w>=1120 && self.h>=700{Profile::Desktop}
        else if self.w==1024 && self.h==768{Profile::Diagnostics}
        else{Profile::Unsupported}
    }
    fn valid(self)->Answer<Desc>{
        if !(1..=2560).contains(&self.w) || !(1..=1440).contains(&self.h) ||
           !(self.w..=self.w+128).contains(&self.pitch){return Err(Error::Mode);}
        let d=Desc::new(self.w,self.h,self.pitch,self.format,BASE,self.pitch*self.h*4);
        d.validate().map_err(|_|Error::Mode)?;
        Ok(d)
    }
}
#[derive(Debug,Clone,Copy)]
pub struct Mapping{pub domain:u64,pub base:u64,pub bytes:u64,pub read:bool,pub write:bool,pub vector:u16}
impl Mapping{
    pub fn fixture(m:Mode)->Answer<Self>{
        m.valid()?;
        Ok(Self{domain:DOMAIN,base:BASE,bytes:(m.w*m.h*4) as u64,read:true,write:false,vector:64})
    }
    fn supported(self,m:Mode)->bool{
        self.domain==DOMAIN && self.base==BASE && self.bytes==(m.w*m.h*4) as u64 &&
        self.read && !self.write && self.vector==64
    }
}
#[derive(Debug,Clone,Copy)]
pub enum Route{Cpu,Missing,Device(Mapping)}
#[derive(Debug)]
pub enum Dispatch{Done(Via),Queued(Fence)}
#[derive(Debug)]
pub struct Fence{output:Arc<()>,id:u64}
pub struct Frame<'a>{
    pub w:usize,pub h:usize,pub pitch:usize,pub format:F,pub scale:usize,pub words:&'a[u32],
}
impl Frame<'_>{
    fn bounds(&self,m:Mode)->Answer<(usize,usize)>{
        if !(1..=3).contains(&self.scale)||self.w==0||self.h==0||self.w>m.w/self.scale||self.h>m.h/self.scale||
           !(self.w..=self.w+128).contains(&self.pitch)||self.words.len()!=self.h*self.pitch{return Err(Error::Size);}
        Ok(((m.w-self.w*self.scale)/2,(m.h-self.h*self.scale)/2))
    }
    // Scalar reference. The fourth byte, pitch gap and outside pixels are never sampled.
    fn reference(&self,m:Mode,left:usize,top:usize)->Vec<u32>{
        let mut out=vec![0;m.w*m.h];
        for y in top..top+self.h*self.scale{
            let row=(y-top)/self.scale*self.pitch;
            for x in left..left+self.w*self.scale{
                let [a,g,c,_]=self.words[row+(x-left)/self.scale].to_le_bytes();
                let value=match self.format{F::Bgr=>Color::rgb(c,g,a),F::Rgb=>Color::rgb(a,g,c)};
                out[y*m.w+x]=value.to_pixel_val(m.format);
            }
        }
        out
    }
    // Model an independent repeat-row command. No byte is visible until completion.
    fn repeat(&self,m:Mode,left:usize,top:usize)->Vec<u32>{
        let mut out=vec![0;m.w*m.h];
        for (y,row) in self.words.chunks_exact(self.pitch).enumerate(){
            let base=(top+y*self.scale)*m.w+left;
            for (i,word) in row[..self.w].iter().enumerate(){
                let v=*word&0x00ff_ffff;
                let value=if self.format==m.format{v}else{v>>16 | (v&0xff00) | (v&255)<<16};
                let from=base+i*self.scale;
                out[from..from+self.scale].fill(value);
            }
            for j in 1..self.scale{out.copy_within(base..base+self.w*self.scale,base+j*m.w);}
        }
        out
    }
}
struct Pending{id:u64,deadline:u64,reference:Vec<u32>,back:Vec<u32>,charge:u64}
pub struct Output{
    root:Arc<()>,mode:Mode,descriptor:Desc,front:Vec<u32>,pending:Option<Pending>,held:Option<(u64,Vec<u32>)>,
    budget:DeviceLedger,serial:u64,time:u64,visible:u64,locked:bool,
}
impl Output{
    pub fn new(mode:Mode)->Answer<Self>{
        let descriptor=mode.valid()?;
        let mut view=Self{
            root:Arc::new(()),mode,descriptor,front:vec![PAD;mode.pitch*mode.h+2*GUARD],
            pending:None,held:None,budget:DeviceLedger::new(32*MIB,4*MIB,true),serial:0,time:0,visible:0,locked:false
        };
        view.blank();
        Ok(view)
    }
    fn blank(&mut self){
        let m=self.mode;
        for i in 0..m.h{let k=GUARD+i*m.pitch;self.front[k..k+m.w].fill(0);}
    }
    pub fn guarded(&self)->bool{
        let m=self.mode;
        let ok=|s:&[u32]|s.iter().all(|v|*v==PAD);
        ok(&self.front[..GUARD]) && ok(&self.front[GUARD+m.h*m.pitch..]) &&
        self.front[GUARD..GUARD+m.h*m.pitch].chunks_exact(m.pitch).all(|s|ok(&s[m.w..]))
    }
    pub fn visible(&self)->Vec<u32>{
        let m=self.mode;
        let mut words=Vec::with_capacity(m.w*m.h);
        for row in self.front[GUARD..GUARD+m.h*m.pitch].chunks_exact(m.pitch){words.extend_from_slice(&row[..m.w]);}
        words
    }
    pub fn stats(&self)->(u64,u64,u64){(self.visible,self.budget.granted,self.budget.quarantined)}
    fn transfer(&mut self,image:&[u32],why:Via)->Answer<Via>{
        let m=self.mode;
        if image.len()!=m.w*m.h || !self.guarded(){return Err(Error::Invariant);}
        let next=self.visible.checked_add(1).ok_or(Error::Stopped)?;
        let target=&mut self.front[GUARD..GUARD+m.h*m.pitch];
        // SAFETY: aligned exclusive u32 storage exactly descriptor.size_bytes long,
        // pitch and dimensions validated together, bounded to this call.
        let mut surface=unsafe{FramebufferSurface::new(&self.descriptor,target.as_mut_ptr().cast())};
        if surface.blit_rect(image,m.w,m.w,m.h,0,0)!=m.w*m.h||!self.guarded(){return Err(Error::Invariant);}
        self.visible=next;
        Ok(why)
    }
    pub fn post(&mut self,f:Frame<'_>,route:Route)->Answer<Dispatch>{
        if self.locked{return Err(Error::Stopped);}
        if self.pending.is_some(){return Err(Error::Busy);}
        let (x,y)=f.bounds(self.mode)?;
        let image=f.reference(self.mode,x,y);
        let why=match route{
            Route::Cpu=>Via::Software,
            Route::Missing=>Via::Unavailable,
            Route::Device(m) if !m.supported(self.mode)=>{
                let fail=fallback::state_after_map_failure();
                if fallback::descriptor_visible(fail)||fallback::fallback_reason(fail).is_none(){return Err(Error::Invariant);}
                Via::InvalidMap
            }
            Route::Device(_) if self.held.is_some()=>Via::Quarantined,
            Route::Device(m)=>{
                if let (Some(id),Some(deadline))=(self.serial.checked_add(1),self.time.checked_add(FENCE_MS)){
                    if self.budget.charge(m.bytes).is_ok(){
                        let back=f.repeat(self.mode,x,y);
                        self.serial=id;
                        self.pending=Some(Pending{id,deadline,reference:image,back,charge:m.bytes});
                        return Ok(Dispatch::Queued(Fence{output:self.root.clone(),id}));
                    }
                }
                Via::Unavailable
            }
        };
        self.transfer(&image,why).map(Dispatch::Done)
    }
    fn abandon(&mut self,p:Pending,reason:Option<Via>)->Answer<Option<Via>>{
        if self.held.is_some(){return Err(Error::Invariant);}
        self.budget.quarantine(p.charge).map_err(|_|Error::Invariant)?;
        self.held=Some((p.id,p.back));
        reason.map(|why|self.transfer(&p.reference,why)).transpose()
    }
    pub fn complete(&mut self,t:&Fence,how:Completion)->Answer<Via>{
        if !Arc::ptr_eq(&t.output,&self.root)||self.pending.as_ref().map(|p|p.id)!=Some(t.id){return Err(Error::Stale);}
        let mut p=self.pending.take().ok_or(Error::Stale)?;
        if how==Completion::WrongBytes{p.back[0]^=1;}
        if how==Completion::Signal && p.reference==p.back{
            self.budget.release(p.charge).map_err(|_|Error::Invariant)?;
            self.transfer(&p.back,Via::Simulated)
        }else{
            let why=if p.reference!=p.back{Via::Corrupt}else{Via::Fault};
            self.abandon(p,Some(why))?.ok_or(Error::Invariant)
        }
    }
    pub fn advance(&mut self,ms:u64)->Answer<Option<Via>>{
        if ms<self.time{self.lock()?;return Err(Error::Clock);}
        self.time=ms;
        if self.pending.as_ref().is_some_and(|p|p.deadline<=ms){
            let p=self.pending.take().ok_or(Error::Invariant)?;
            return self.abandon(p,Some(Via::Timeout));
        }
        Ok(None)
    }
    pub fn reset(&mut self)->Answer<Option<Via>>{
        if let Some(p)=self.pending.take(){return self.abandon(p,Some(Via::Reset));}
        Ok(None)
    }
    // Only a trusted simulated reset completion releases an abandoned buffer.
    pub fn quiesced(&mut self,t:&Fence)->Answer<()>{
        if !Arc::ptr_eq(&t.output,&self.root)||self.held.as_ref().map(|p|p.0)!=Some(t.id){return Err(Error::Stale);}
        if let Some((_,mut data))=self.held.take(){data.fill(0);}
        self.budget.drain();
        Ok(())
    }
    pub fn lock(&mut self)->Answer<()>{
        self.blank();self.locked=true;
        if let Some(p)=self.pending.take(){self.abandon(p,None)?;}
        Ok(())
    }
    pub fn is_locked(&self)->bool{self.locked}
    pub fn configure(&mut self,m:Mode)->Answer<()>{
        let next=m.valid()?;
        let mut data=vec![PAD;m.pitch*m.h+2*GUARD];
        if let Some(p)=self.pending.take(){self.abandon(p,None)?;}
        self.front.fill(0);
        core::mem::swap(&mut self.front,&mut data);
        self.descriptor=next;self.mode=m;self.blank();
        Ok(())
    }
}
