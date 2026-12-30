//! Host supervisor model. No machine power calls, actuators or real credentials.
use device_bay::{Seat,Bay,Access,Media,Mixer,Report,Delivery,DeliveryState};
use scanout::{Mode,Output,Frame,Mapping,Route,Fence,Dispatch,Profile,Via,framebuffer::PixelFormat::Bgr};
use publication::{Document,Loss};
use std::sync::Arc;

pub const TARGET:Mode=Mode{w:1280,h:720,pitch:1312,format:Bgr};
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum Reason{Locked,WrongPhase,Denied,Flush,Display,Input,Service,Time,Storage,PowerLoss,Busy}
pub type R<T>=Result<T,Reason>;
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum Aim{Suspend,Shutdown}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum Phase{Locked,Active,Flush,Quiesce,Barrier,Enter,Off,Sleep,Timer,Display,Input,Mount,Recovery}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum Supervisor{
    Ready,Failed,Interrupted(usize,LossPoint),
    Wake{elapsed:u64,independent:u64},Screen{width:usize,height:usize,pitch:usize},Neutral{keys:[u8;8],mouse:[u8;3]}
}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum LossPoint{Before,After,Partial}
#[derive(Debug)]
pub struct Session(Arc<()>);
#[derive(Debug)]
pub struct Request(Arc<()>,Phase);
pub struct Host{
    phase:Phase,aim:Aim,edge:Arc<()>,owner:Option<Arc<()>>,timer:u64,media:Media,confirmed:Document,
    bay:Bay,volume:Option<Access>,audio:Mixer,seat:Seat,display:Output,fence:Option<Fence>,stopped:Option<Reason>,
}
impl Host{
    pub fn locked(data:&[u8],now:u64)->R<Self>{
        let media=Media::seeded(data).map_err(|_|Reason::Storage)?;
        let confirmed=media.inspect().map_err(|_|Reason::Storage)?;
        let mut display=Output::new(TARGET).map_err(|_|Reason::Display)?;
        display.lock().map_err(|_|Reason::Display)?;
        let mut seat=Seat::start(true).map_err(|_|Reason::Input)?;
        seat.detach();
        Ok(Self{phase:Phase::Locked,aim:Aim::Suspend,edge:Arc::new(()),owner:None,timer:now,confirmed,media,
            bay:Bay::empty(),volume:None,audio:Mixer::connect(false),seat,display,fence:None,stopped:None})
    }
    pub fn phase(&self)->Phase{self.phase}
    pub fn reason(&self)->Option<Reason>{self.stopped}
    pub fn time(&self)->u64{self.timer}
    pub fn committed(&self)->u64{self.confirmed.tx}
    pub fn matches_receipt(&self)->bool{self.media.inspect().as_ref()==Ok(&self.confirmed)}
    /// Observer in the synthetic harness. Never exported by a desktop endpoint.
    #[cfg(synthetic_observer)]
    pub fn fixture_status(&self)->R<Document>{self.media.inspect().map_err(|_|Reason::Storage)}
    pub fn blank_and_blocked(&self)->bool{
        self.phase!=Phase::Active && self.owner.is_none() && self.audio.quiet() &&
        self.display.is_locked() && self.display.guarded() && self.display.visible().into_iter().all(|v|v==0) &&
        !self.seat.armed()
    }
    pub fn isolated(&self)->bool{
        self.blank_and_blocked() && self.volume.is_none() && !self.bay.mounted() &&
        self.fence.is_none() && self.display.stats().1==0 && self.display.stats().2==0
    }
    pub fn current(&self,s:&Session)->bool{
        self.phase==Phase::Active && self.owner.as_ref().is_some_and(|a|Arc::ptr_eq(a,&s.0))
    }
    fn transition(&mut self,phase:Phase){self.phase=phase;self.edge=Arc::new(());}
    fn seal(&mut self)->R<()>{
        self.owner=None;
        self.audio.disconnect();
        self.seat.detach();
        self.display.lock().map_err(|_|Reason::Display)
    }
    fn fail(&mut self,reason:Reason)->Reason{
        let why=self.seal().err().unwrap_or(reason);
        self.volume=None;self.bay.remove();self.stopped=Some(why);self.transition(Phase::Recovery);
        why
    }
    // The boolean models an independent, current supervisor decision.
    pub fn login(&mut self,verified:bool)->R<Session>{
        if self.phase!=Phase::Locked{return Err(Reason::WrongPhase);}
        if !verified{return Err(Reason::Denied);}
        if !self.isolated()||!self.matches_receipt()||self.bay.pending(){return Err(self.fail(Reason::Storage));}
        let mut seat=Seat::start(true).map_err(|_|Reason::Input)?;
        seat.observe(1,self.timer,Report::Keys([0;8]));seat.observe(2,self.timer,Report::Mouse([0;3]));
        let mut display=Output::new(TARGET).map_err(|_|Reason::Display)?;
        display.advance(self.timer).map_err(|_|Reason::Time)?;
        self.volume=Some(self.bay.attach(&self.media,11,true).map_err(|_|Reason::Storage)?);
        self.display=display;self.seat=seat;self.audio=Mixer::connect(false);
        let key=Arc::new(());self.owner=Some(key.clone());self.transition(Phase::Active);
        Ok(Session(key))
    }
    // The fixture queues one write, a held key, stereo audio and optionally a fence.
    pub fn exercise(&mut self,s:&Session,bytes:&[u8],pending_frame:bool)->R<()>{
        if !self.current(s){return Err(Reason::Locked);}
        if self.bay.pending()||self.fence.is_some(){return Err(Reason::Busy);}
        if bytes.len()>publication::MAX{return Err(Reason::Storage);}
        if pending_frame && self.timer.checked_add(16).is_none(){return Err(Reason::Time);}
        let port=self.audio.request(11,false,true,256).map_err(|_|Reason::Service)?;
        self.audio.mute(false);
        self.audio.play(&port,11,&[[2,-1];64]).map_err(|_|Reason::Service)?;
        if !matches!(self.seat.observe(3,self.timer,Report::Keys([0,0,4,0,0,0,0,0])),Delivery::Input(_)){
            return Err(Reason::Input);
        }
        let frame=||Frame{w:7,h:4,pitch:7,format:Bgr,scale:2,words:&[0x256889;28]};
        if !matches!(self.display.post(frame(),Route::Cpu),Ok(Dispatch::Done(Via::Software))){return Err(Reason::Display);}
        if pending_frame{
            let map=Mapping::fixture(TARGET).map_err(|_|Reason::Display)?;
            let Ok(Dispatch::Queued(t))=self.display.post(frame(),Route::Device(map))else{return Err(Reason::Display)};
            self.fence=Some(t);
        }
        self.bay.stage(&self.media,self.volume.as_ref().ok_or(Reason::Storage)?,11,bytes).map_err(|_|Reason::Storage)?;
        Ok(())
    }
    pub fn begin(&mut self,s:&Session,aim:Aim)->R<()>{
        if !self.current(s){return Err(Reason::Locked);}
        self.aim=aim;
        if let Err(e)=self.seal(){return Err(self.fail(e));}
        self.transition(Phase::Flush);
        Ok(())
    }
    pub fn request(&self)->R<Request>{
        match self.phase{
            Phase::Recovery|Phase::Active|Phase::Locked|Phase::Off=>Err(Reason::WrongPhase),
            _=>Ok(Request(self.edge.clone(),self.phase))
        }
    }
    pub fn loss(&mut self){self.fail(Reason::PowerLoss);}
    pub fn advance(&mut self,t:&Request,reply:Supervisor)->R<Phase>{
        if !Arc::ptr_eq(&t.0,&self.edge)||t.1!=self.phase{return Err(Reason::WrongPhase);}
        match self.step(reply){
            Ok(p)=>{self.transition(p);Ok(p)}
            Err(e)=>Err(self.fail(e))
        }
    }
    fn step(&mut self,r:Supervisor)->R<Phase>{
        use Phase::*;
        use Supervisor::*;
        if r==Failed{return Err(Reason::Service);}
        match (self.phase,r){
            (Flush,Ready|Interrupted(..))=>{
                if !self.blank_and_blocked(){return Err(Reason::Locked);}
                let cut=match r{
                    Interrupted(i,when)=>Some((i,match when{
                        LossPoint::Before=>Loss::Before,LossPoint::After=>Loss::After,LossPoint::Partial=>Loss::Prefix(113),
                    })),_=>None,
                };
                if self.bay.pending(){
                    let a=self.volume.as_ref().ok_or(Reason::Storage)?;
                    if self.bay.flush(&mut self.media,a,11,cut)!=Ok(DeliveryState::Committed){return Err(Reason::Flush);}
                    self.confirmed=self.media.inspect().map_err(|_|Reason::Storage)?;
                }else if cut.is_some(){return Err(Reason::WrongPhase);}
                if !self.matches_receipt(){return Err(Reason::Storage);}
                self.volume=None;self.bay.remove();Ok(Quiesce)
            }
            (Quiesce,Ready)=>{
                if let Some(f)=self.fence.as_ref(){
                    self.display.quiesced(f).map_err(|_|Reason::Display)?;
                    self.fence=None;
                }
                if !self.isolated()||self.bay.pending(){return Err(Reason::Service);}
                Ok(Barrier)
            }
            (Barrier,Ready)=>{
                if !self.isolated() || !self.matches_receipt() || self.bay.pending(){return Err(Reason::Storage);}
                Ok(Enter)
            }
            (Enter,Ready)=>Ok(if self.aim==Aim::Shutdown{Off}else{Sleep}),
            (Sleep,Ready)=>Ok(Timer),
            (Timer,Wake{elapsed,independent})=>{
                if !(1..=86_400_000).contains(&elapsed)||elapsed!=independent{return Err(Reason::Time);}
                self.timer=self.timer.checked_add(elapsed).ok_or(Reason::Time)?;
                Ok(Display)
            }
            (Display,Screen{width,height,pitch})=>{
                let mode=Mode{w:width,h:height,pitch,format:Bgr};
                if mode.profile()!=Profile::Desktop || (width,height,pitch)!=(TARGET.w,TARGET.h,TARGET.pitch){
                    return Err(Reason::Display);
                }
                let mut view=Output::new(mode).map_err(|_|Reason::Display)?;
                view.advance(self.timer).map_err(|_|Reason::Time)?;
                view.lock().map_err(|_|Reason::Display)?;
                self.display=view;Ok(Input)
            }
            (Input,Neutral{keys,mouse})=>{
                let mut seat=Seat::start(true).map_err(|_|Reason::Input)?;
                seat.observe(1,self.timer,Report::Keys(keys));seat.observe(2,self.timer,Report::Mouse(mouse));
                if !seat.armed(){return Err(Reason::Input);}
                seat.detach();
                self.seat=seat;Ok(Mount)
            }
            (Mount,Ready)=>{
                if !self.matches_receipt() || !self.isolated() || self.bay.pending(){return Err(Reason::Storage);}
                Ok(Locked)
            }
            _=>Err(Reason::WrongPhase)
        }
    }
}

// Proposals only. No function here can select a real disk or authorize installation.
pub mod trial{
    #[derive(Clone,Copy,Debug,PartialEq,Eq)]
    pub struct Inventory{
        pub catalog:u64,pub profile:u64,pub candidate:u64,pub namespace:u64,pub capacity:u64,
        pub map:u64,pub backup:u64,pub recovery:u64,pub change:u64,
    }
    #[derive(Clone,Copy,Debug,PartialEq,Eq)]
    pub struct Review{
        pub matches:u8,pub protected:bool,pub trusted:bool,pub consent:bool,pub readonly:bool,
        pub overlay:bool,pub isolated:bool,pub recovery_open:bool,pub backup_verified:bool,
        pub restore_rehearsed:bool,pub rollback_ready:bool,pub healthy:bool,pub quiet:bool,
    }
    #[derive(Clone,Copy,Debug,PartialEq,Eq)]
    pub enum Decision{Stop,TrialProposal,SeparateInstallReview}
    pub fn decide(before:Inventory,now:Inventory,r:Review)->Decision{
        if before!=now || [now.catalog,now.profile,now.candidate,now.change].contains(&0)
            || !r.trusted || !r.consent || !r.readonly || !r.overlay || !r.isolated {
            return Decision::Stop;
        }
        if now.namespace==0 && r.matches==0 && now.capacity==0 && now.map==0{
            return Decision::TrialProposal;
        }
        if r.protected || r.matches!=1 || [now.namespace,now.capacity,now.map,now.backup,now.recovery].contains(&0)
          || !(r.recovery_open && r.backup_verified && r.restore_rehearsed && r.rollback_ready && r.healthy && r.quiet){
            return Decision::Stop;
        }
        Decision::SeparateInstallReview
    }
}
