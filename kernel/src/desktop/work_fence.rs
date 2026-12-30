//! Exclusive, single-output supervisor for the in-memory workspace.
//!
//! Only the trusted owner may construct this or submit authentication/reset
//! results. Input producers get a Delivery on attachment and retain that exact
//! value with their batches. This module has no transport or login mechanism.
//! The fixed demonstration account is the only supported principal.
#![no_std]
#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicU64, Ordering};
use aios_service_proto::ids::{AccountId,EndpointId,OpCode};
use aios_capability::{cap::Scope,grant::GrantTable,opset::OpSet};
use aios_ps2kbd::SequencedInput;
use desktop_apps::wm::PixelAllocator;
use work_path::{Drain,Mode,Output,Path,Plane};
use work_runtime::{Session,State};

const INPUT:EndpointId=EndpointId(1);
const ROUTE:OpCode=OpCode(1);
const ALL:u8=31;

#[derive(Debug,Copy,Clone,PartialEq,Eq)]
pub enum Phase {Locked,Open,Draining,Quarantined}
#[derive(Debug,Copy,Clone,PartialEq,Eq)]
pub enum Failed {Unavailable,Account,Stale,Clock,Output,Workspace,Input,Reset,Exhausted}
type Answer<T>=Result<T,Failed>;

#[derive(Copy,Clone,PartialEq,Eq)]
pub struct Delivery(u64);
#[derive(Debug,Copy,Clone,PartialEq,Eq)]
#[repr(u8)]
pub enum Owner {Input=1, Files=2, Intelligence=4, Keys=8, Protection=16}
const OWNERS:[Owner;5]=[Owner::Protection,Owner::Input,Owner::Files,Owner::Intelligence,Owner::Keys];

/// Move one request to each trusted reset handler. Never send these to apps.
pub struct Request {generation:u64,owner:Owner}
impl Request {
    pub fn owner(&self)->Owner { self.owner }
}

/// A report about the named handler's work. The caller must obtain these
/// from the real owners. Missing reports do not imply successful teardown.
pub enum Report {
    InputFlushed(Drain), FilesClosedAndReconciled, CachesAndRequestsGone,
    KeysRetired, Inhibited, Failed,
}

/// Counters cannot contain an account, input, path, pixel, key or request body.
#[derive(Default,Clone,Copy,Debug,PartialEq,Eq)]
pub struct Record {
    pub grants_revoked:usize, pub display_blank:bool, pub pending:u8,
}

fn allocate()->Answer<u64> {
    static NEXT:AtomicU64=AtomicU64::new(1);
    NEXT.fetch_update(Ordering::Relaxed,Ordering::Relaxed,|v|v.checked_add(1))
        .map_err(|_|Failed::Exhausted)
}
fn same(a:Drain,b:Drain)->bool {
    a.neutral && b.neutral && a.feed==b.feed && a.audit==b.audit
}

// Pin the target even if the driver reports a different mapping between
// the preflight and Path's first sample. Refuse any substituted output.
struct Bound<'a,O>(&'a mut O,Mode);
impl<O:Output> Output for Bound<'_,O>{
    fn mode(&self)->Option<Mode>{
        self.0.mode().filter(|current|*current==self.1)
    }
    fn write(&mut self,m:Mode,x:usize,y:usize,p:&[u32])->usize {
        if self.mode()!=Some(m){return 0;}
        self.0.write(m,x,y,p)
    }
}

/// Exclusive polling places lock between synchronous publishing turns. It
/// cannot interrupt an in-flight call to a blocked driver or an untrusted owner.
pub struct Seat<O:Output>{
    output:O, mode:Mode, hz:u64, last:u64, until:u64,
    phase:Phase, generation:u64, active:Option<Path>, grants:GrantTable,
    pending:Option<[Request;5]>, fresh:Option<Drain>, record:Record,
}
impl<O:Output> Seat<O>{
    pub fn new(mut output:O,hz:u64,now:u64)->Answer<Self>{
        let mode=output.mode().ok_or(Failed::Output)?;
        if !Plane::bind(mode).ok_or(Failed::Output)?.clear(&mut output){return Err(Failed::Output);}
        if !(1_000_000..=20_000_000_000).contains(&hz){return Err(Failed::Clock);}
        Ok(Self{output,mode,hz,last:now,until:0,phase:Phase::Locked,generation:0,
            active:None,grants:GrantTable::new(),pending:None,fresh:None,
            record:Record{display_blank:true,..Record::default()}})
    }
    pub fn phase(&self)->Phase { self.phase }
    pub fn record(&self)->Record { self.record }
    pub fn attached(&self)->bool { self.active.is_some() }
    pub fn capability_count(&self)->usize {self.grants.len()}

    /// No account switching. A fresh trusted decision is required on every call.
    /// The demo workspace opens with no previous project, clipboard or UI.
    pub fn after_authentication(&mut self,account:AccountId,now:u64,neutral:Drain,
            pixels:&'static dyn PixelAllocator)->Answer<Delivery>{
        self.tick(now)?;
        if self.phase!=Phase::Locked {return Err(Failed::Unavailable);}
        if account.0!=Session::workspace_user(){return Err(Failed::Account);}
        if !neutral.neutral || self.fresh.is_some_and(|r|!same(r,neutral)){
            return Err(self.hold(Failed::Input));
        }
        let id=allocate().map_err(|e|self.hold(e))?;
        self.record=Record::default();
        // Quarantine by default until the entire first frame has arrived.
        self.phase=Phase::Quarantined;
        let path=match Path::begin(neutral,pixels,self.hz,now,&mut Bound(&mut self.output,self.mode)) {
            Ok(p)=>p,
            Err(_)=>{
                self.record.display_blank=self.clear();
                return Err(Failed::Workspace);
            }
        };
        if self.output.mode()!=Some(self.mode){
            self.record.display_blank=path.retire(&mut self.output);
            return Err(Failed::Output);
        }
        self.grants=GrantTable::new();
        self.grants.grant(account,Scope::Endpoint(INPUT),OpSet::from_range(1..=1),None);
        self.active=Some(path);
        self.fresh=None;
        self.generation=id;
        self.phase=Phase::Open;
        Ok(Delivery(id))
    }

    /// Deliver only batches bearing the generation attached at input acquisition.
    pub fn deliver(&mut self,key:Delivery,now:u64,events:&[SequencedInput],d:Drain)->Answer<State>{
        if self.phase!=Phase::Open || key.0!=self.generation{return Err(Failed::Stale);}
        self.tick(now)?;
        let user=AccountId(Session::workspace_user());
        if self.grants.check(user,INPUT,ROUTE,0).is_err(){return Err(self.hold(Failed::Input));}
        let result=match self.active.as_mut(){
            Some(p)=>p.poll(now,events,d,&mut self.output),
            None=>return Err(self.hold(Failed::Workspace)),
        };
        match result {
            Ok(State::Exited)=>{self.lock(now)?;Ok(State::Exited)}
            Ok(state)=>Ok(state),
            Err(_)=>Err(self.hold(Failed::Workspace)),
        }
    }
    fn clear(&mut self)->bool {
        Plane::bind(self.mode).is_some_and(|p|p.clear(&mut self.output))
    }
    fn retire(&mut self){
        let generation=self.generation;
        self.generation=0;
        self.phase=Phase::Quarantined;
        self.fresh=None;
        self.pending=Some(OWNERS.map(|owner|Request{generation,owner}));
        self.record.pending=ALL;
        self.record.grants_revoked=self.grants.revoke_account(AccountId(Session::workspace_user()));
        let old=self.active.take();
        self.record.display_blank=match old{
            Some(p)=>p.retire(&mut self.output),
            None=>self.clear(),
        };
    }
    fn hold(&mut self,e:Failed)->Failed{
        if self.phase==Phase::Open { self.retire(); }
        self.phase=Phase::Quarantined;
        self.fresh=None;
        e
    }
    /// A lock does not depend on a still-valid client grant. The caller must
    /// continue to dispatch reset requests even when this reports a failure.
    pub fn lock(&mut self,now:u64)->Answer<()>{
        if self.phase!=Phase::Open{return Err(Failed::Unavailable);}
        let generation=self.generation;
        self.retire();
        if !self.record.display_blank || self.output.mode()!=Some(self.mode){return Err(Failed::Output);}
        if self.record.grants_revoked!=1 || !self.grants.is_empty(){return Err(Failed::Reset);}
        if now<self.last{return Err(Failed::Clock);}
        self.until=now.checked_add(self.hz).ok_or(Failed::Clock)?;
        self.last=now;
        self.phase=Phase::Draining;
        self.generation=generation;
        Ok(())
    }
    pub fn take_requests(&mut self)->Option<[Request;5]>{self.pending.take()}

    /// Call from the trusted event loop even when all clients have gone quiet.
    /// The deadline is exclusive. Silence keeps admission closed unconditionally.
    pub fn tick(&mut self,now:u64)->Answer<()> {
        if self.phase==Phase::Quarantined {return Err(Failed::Unavailable);}
        if now<self.last || (self.phase==Phase::Draining && now>=self.until) {
            return Err(self.hold(Failed::Clock));
        }
        self.last=now;
        if self.output.mode()!=Some(self.mode) {
            let e=self.hold(Failed::Output);
            self.record.display_blank=false;
            return Err(e);
        }
        Ok(())
    }
    pub fn acknowledge(&mut self,request:Request,report:Report,now:u64)->Answer<Phase>{
        if self.phase!=Phase::Draining || request.generation!=self.generation ||
            self.record.pending & request.owner as u8==0 {return Err(Failed::Stale);}
        self.tick(now)?;
        match (request.owner,report) {
            (Owner::Input,Report::InputFlushed(d)) if d.neutral=>self.fresh=Some(d),
            (Owner::Files,Report::FilesClosedAndReconciled) |
            (Owner::Intelligence,Report::CachesAndRequestsGone) |
            (Owner::Keys,Report::KeysRetired) |
            (Owner::Protection,Report::Inhibited)=>{},
            _=>return Err(self.hold(Failed::Reset)),
        }
        self.record.pending &= !(request.owner as u8);
        if self.record.pending==0 {
            if self.fresh.is_none() || self.active.is_some() || !self.grants.is_empty() ||
                self.pending.is_some() || !self.record.display_blank {return Err(self.hold(Failed::Reset));}
            self.phase=Phase::Locked;
            self.generation=0;
        }
        Ok(self.phase)
    }
}
impl<O:Output> Drop for Seat<O>{
    fn drop(&mut self){
        if self.phase==Phase::Open {self.retire();}
    }
}
