//! S04 offline model. Neither slot contains executable code in this lab.
//! Trusted provisioning, time, checkpoint freshness and health attestation are
//! caller responsibilities. A caller must not serve a saved older checkpoint.
use core::sync::atomic::{AtomicUsize,Ordering};
use publication::{Disk,Options,MAX};
#[path="provider.rs"]
mod provider;
pub use provider::digest;
#[cfg(all(test,meow_openssl))]
#[path="update_checks.rs"]
mod checks;
pub type Hash=[u8;32];
pub type Result<T>=std::result::Result<T,Error>;

#[derive(Debug,Clone,Copy,Eq,PartialEq)]
pub enum Error {
    Format,Unavailable,Signature,Clock,Expired,Scope,Key,Rollback,
    Schema,Integrity,Pending,Recovery,NoTrial,Stale,Exhausted,
}
#[derive(Debug,Clone,Copy)]
pub enum Clock{Unknown,Trusted(u64)}
const PERIOD:u64=7*24*3600;
const ROTATIONS:usize=32;
const MAX_TRIALS:u8=3;
const MAX_UPTIME:u64=180;
static SEQUENCE:AtomicUsize=AtomicUsize::new(1);

#[derive(Debug,Clone,Copy,Eq,PartialEq)]
pub struct Candidate {
    pub family:Hash,pub key_epoch:u64,pub version:u64,pub issued:u64,pub expires:u64,
    pub min_schema:u32,pub max_schema:u32,pub trials:u8,pub image:Hash,pub size:u32,
}
impl Candidate {
    /// All fields are fixed width, in this exact order. No optional extensions.
    pub fn bytes(&self)->Vec<u8>{
        let mut out=b"MEOWUP01".to_vec();
        out.extend_from_slice(&self.family);
        for v in [self.key_epoch,self.version,self.issued,self.expires]{out.extend_from_slice(&v.to_le_bytes());}
        out.extend_from_slice(&self.min_schema.to_le_bytes());
        out.extend_from_slice(&self.max_schema.to_le_bytes());
        out.push(self.trials);
        out.extend_from_slice(&self.image);
        out.extend_from_slice(&self.size.to_le_bytes());
        out
    }
    fn read(bytes:&[u8])->Result<Self>{
        let mut p=bytes;
        fn take<const N:usize>(p:&mut &[u8])->Result<[u8;N]>{
            if p.len()<N{return Err(Error::Format);}
            let (head,rest)=p.split_at(N);
            *p=rest;
            head.try_into().map_err(|_|Error::Format)
        }
        if take::<8>(&mut p)?!=*b"MEOWUP01"{return Err(Error::Format);}
        let t=Self{family:take(&mut p)?,key_epoch:u64::from_le_bytes(take(&mut p)?),
            version:u64::from_le_bytes(take(&mut p)?),issued:u64::from_le_bytes(take(&mut p)?),
            expires:u64::from_le_bytes(take(&mut p)?),min_schema:u32::from_le_bytes(take(&mut p)?),
            max_schema:u32::from_le_bytes(take(&mut p)?),trials:take::<1>(&mut p)?[0],
            image:take(&mut p)?,size:u32::from_le_bytes(take(&mut p)?)};
        if !p.is_empty() || t.bytes()!=bytes || !(1..=MAX_TRIALS).contains(&t.trials) ||
            t.version==0 || t.min_schema==0 || t.min_schema>t.max_schema || t.issued==0 ||
            t.expires<=t.issued || t.expires-t.issued>PERIOD || !(1..=MAX).contains(&(t.size as usize)){
            return Err(Error::Format);
        }
        Ok(t)
    }
    fn check_time(self,now:u64)->Result<()>{
        if now<self.issued{return Err(Error::Clock);}
        if now>=self.expires{return Err(Error::Expired);}
        Ok(())
    }
}
#[derive(Clone,Copy,Debug)]
pub struct Rotation{
    pub family:Hash,pub from:Hash,pub into:Hash,pub epoch:u64,pub issued:u64,pub expires:u64,
}
impl Rotation{
    pub fn bytes(&self)->Vec<u8>{
        let mut out=b"MEOWKEY1".to_vec();
        for v in [self.family,self.from,self.into]{out.extend_from_slice(&v);}
        for v in [self.epoch,self.issued,self.expires]{out.extend_from_slice(&v.to_le_bytes());}
        out
    }
}

#[derive(Debug,Clone,Copy,Eq,PartialEq)]
struct Image{slot:u8,version:u64,digest:Hash,len:u32}
impl Image{
    fn add(self,v:&mut Vec<u8>){
        v.push(self.slot);
        v.extend_from_slice(&self.version.to_le_bytes());
        v.extend_from_slice(&self.digest);
        v.extend_from_slice(&self.len.to_le_bytes());
    }
}
#[derive(Debug,Clone,Eq,PartialEq)]
struct Trial {target:Image,statement:Candidate,signature:[u8;64],remaining:u8}
#[derive(Clone,Debug,Eq,PartialEq)]
struct State{
    family:Hash,root:Hash,release:Hash,retired:Vec<Hash>,key_epoch:u64,
    schema:u32,generation:u64,floor:u64,good:Image,pending:Option<Trial>,
}
impl State{
    fn pack(&self)->Vec<u8>{
        let mut out=b"MEOWAB01".to_vec();
        for v in [self.family,self.root,self.release]{out.extend_from_slice(&v);}
        for v in [self.key_epoch,self.generation,self.floor]{out.extend_from_slice(&v.to_le_bytes());}
        out.extend_from_slice(&self.schema.to_le_bytes());
        out.push(self.retired.len()as u8);
        for k in &self.retired{out.extend_from_slice(k);}
        self.good.add(&mut out);
        if let Some(p)=&self.pending{
            out.push(1);
            p.target.add(&mut out);
            out.extend_from_slice(&p.statement.bytes());
            out.extend_from_slice(&p.signature);
            out.push(p.remaining);
        }else{out.push(0);}
        out
    }
}

/// Supervisor-protected values outside the untrusted media. A real deployment
/// needs a durable freshness service. This exercise retains it in memory.
#[derive(Clone)]
pub struct Checkpoint {current:State,intent:Option<State>,clock:u64}
#[derive(Clone)]
pub struct Media {control:Vec<u8>,images:[Vec<u8>;2]}

#[derive(Debug)]
pub struct Permit{serial:usize,image:Image}
impl Permit{
    pub fn version(&self)->u64{self.image.version}
    pub fn image(&self)->Hash{self.image.digest}
    pub fn slot(&self)->u8{self.image.slot}
}
#[derive(Clone,Copy,Debug)]
pub struct Health{
    pub running:Hash,pub schema:u32,pub init:bool,pub display:bool,
    pub input:bool,pub files:bool,pub services:bool,
}
#[derive(Debug,Clone,Copy,Eq,PartialEq)]
pub enum Disposition{Committed,Reverted}

pub struct Supervisor{
    anchor:Checkpoint,
    control:Disk,
    slots:[Disk;2],
    active:bool,
    trial:Option<(usize,u64)>,
}

impl Supervisor{
    pub fn provision(family:Hash,root:Hash,release:Hash,version:u64,schema:u32,original:&[u8])->Result<Self>{
        if [family,root,release].contains(&[0;32]) || root==release || schema==0 || version==0 ||
            original.is_empty() || original.len()>MAX {return Err(Error::Format);}
        let good=Image{slot:0,version,digest:digest(original)?,len:original.len()as u32};
        let current=State{family,root,release,retired:Vec::new(),key_epoch:1,schema,generation:1,
            floor:version,good,pending:None};
        let control=Disk::format(Some(&current.pack()));
        let slots=[Disk::format(Some(original)),Disk::format(None)];
        let mut s=Self{anchor:Checkpoint{current,intent:None,clock:0},control,slots,active:false,trial:None};
        s.reconcile()?;
        Ok(s)
    }
    pub fn checkpoint(&self)->Checkpoint{self.anchor.clone()}
    pub fn media(&self)->Media{
        Media{control:self.control.stable().into(),images:self.slots.each_ref().map(|v|v.stable().into())}
    }
    pub fn restart(anchor:Checkpoint,media:&Media)->Result<Self>{
        if media.control.len()!=19*512 || media.images.iter().any(|d|d.len()!=19*512){return Err(Error::Format);}
        let mut s=Self{anchor,control:Disk::from_stable(&media.control),
            slots:media.images.each_ref().map(|d|Disk::from_stable(d)),active:false,trial:None};
        s.reconcile()?;
        Ok(s)
    }
    fn examine(&mut self,expected:Image)->Result<()>{
        let actual=self.slots[expected.slot as usize].recover().map_err(|_|Error::Recovery)?;
        let raw=actual.data.ok_or(Error::Integrity)?;
        if raw.len()!=expected.len as usize || digest(&raw)?!=expected.digest{return Err(Error::Integrity);}
        Ok(())
    }
    fn reconcile(&mut self)->Result<()>{
        self.active=false;
        self.trial=None;
        let doc=self.control.recover().map_err(|_|Error::Recovery)?;
        if doc.tx.checked_add(1)!=Some(doc.generation){return Err(Error::Recovery);}
        let actual=doc.data.ok_or(Error::Recovery)?;
        let same=|s:&State| s.generation==doc.generation && s.pack()==actual;
        let chosen=if same(&self.anchor.current){self.anchor.current.clone()}
            else{self.anchor.intent.as_ref().filter(|s|same(s)).cloned().ok_or(Error::Rollback)?};
        self.examine(chosen.good)?;
        self.anchor.current=chosen;self.anchor.intent=None;self.active=true;
        Ok(())
    }
    fn state(&self)->Result<&State>{
        if !self.active{return Err(Error::Recovery);}
        Ok(&self.anchor.current)
    }
    pub fn status(&self)->Result<(u64,u64,u64,Option<u8>)>{
        let s=self.state()?;
        Ok((s.good.version,s.floor,s.key_epoch,s.pending.as_ref().map(|t|t.remaining)))
    }
    pub fn fallback(&mut self)->Result<(u8,u64,Hash)>{
        let image=self.state()?.good;
        self.examine(image)?;
        Ok((image.slot,image.version,image.digest))
    }
    fn trusted(&mut self,time:Clock)->Result<u64>{
        let Clock::Trusted(t)=time else{return Err(Error::Clock);};
        if t==0 || t<self.anchor.clock{return Err(Error::Clock);}
        self.anchor.clock=t;Ok(t)
    }
    fn publish(&mut self,mut next:State)->Result<()>{
        let current=self.state()?.generation;
        next.generation=current.checked_add(1).ok_or(Error::Exhausted)?;
        let raw=next.pack();
        if raw.len()>MAX{return Err(Error::Exhausted);}
        let t=self.control.token().map_err(|_|Error::Recovery)?;
        self.trial=None;self.active=false;
        self.anchor.intent=Some(next);
        self.control.commit(t,current,&raw,Options::default()).map_err(|_|Error::Recovery)?;
        self.reconcile()?;
        if self.state()?.generation!=current+1{self.active=false;return Err(Error::Recovery);}
        Ok(())
    }

    pub fn rotate(&mut self,request:Rotation,by_root:&[u8;64],by_next:&[u8;64],time:Clock)->Result<()>{
        let now=self.trusted(time)?;
        let mut s=self.state()?.clone();
        if request.family!=s.family || request.from!=s.release ||
           request.epoch!=s.key_epoch.checked_add(1).ok_or(Error::Exhausted)? ||
           [s.root,s.release,[0;32]].contains(&request.into) || s.retired.contains(&request.into){
            return Err(Error::Key);
        }
        if s.retired.len()>=ROTATIONS{return Err(Error::Exhausted);}
        if request.issued==0 || now<request.issued || now>=request.expires ||
            request.expires-request.issued>PERIOD{return Err(Error::Expired);}
        let bytes=request.bytes();
        provider::verify(&s.root,by_root,&bytes)?;
        provider::verify(&request.into,by_next,&bytes)?;
        s.retired.push(s.release);
        s.key_epoch=request.epoch;s.release=request.into;s.pending=None;
        self.publish(s)
    }
    fn verify(s:&State,m:Candidate,sig:&[u8;64],now:u64)->Result<()>{
        if m.family!=s.family{return Err(Error::Scope);}
        if m.key_epoch!=s.key_epoch{return Err(Error::Key);}
        provider::verify(&s.release,sig,&m.bytes())?;
        m.check_time(now)?;
        if !(m.min_schema..=m.max_schema).contains(&s.schema){return Err(Error::Schema);}
        Ok(())
    }
    pub fn stage(&mut self,metadata:&[u8],signature:&[u8;64],image:&[u8],time:Clock)->Result<()>{
        let now=self.trusted(time)?;
        let mut s=self.state()?.clone();
        if s.pending.is_some(){return Err(Error::Pending);}
        let m=Candidate::read(metadata)?;
        Self::verify(&s,m,signature,now)?;
        if m.version<=s.floor{return Err(Error::Rollback);}
        if image.len()!=m.size as usize || digest(image)?!=m.image{return Err(Error::Integrity);}
        self.examine(s.good)?;
        let target=Image{slot:1-s.good.slot,version:m.version,digest:m.image,len:m.size};
        let other=&mut self.slots[target.slot as usize];
        let prior=other.recover().map_err(|_|Error::Recovery)?;
        let t=other.token().map_err(|_|Error::Recovery)?;
        let tx=prior.tx.checked_add(1).ok_or(Error::Exhausted)?;
        other.commit(t,tx,image,Options::default()).map_err(|_|Error::Recovery)?;
        self.examine(target)?;
        s.floor=m.version;
        s.pending=Some(Trial{target,statement:m,signature:*signature,remaining:m.trials});
        self.publish(s)
    }
    /// Only the trusted supervisor may use the returned single-use permit.
    /// Restart drops an outstanding permit and cannot refund a consumed trial.
    pub fn trial(&mut self,time:Clock)->Result<Permit>{
        if self.trial.is_some(){return Err(Error::Pending);}
        let now=self.trusted(time)?;
        let mut s=self.state()?.clone();
        let p=s.pending.as_mut().ok_or(Error::NoTrial)?;
        if p.remaining==0{self.cancel()?;return Err(Error::Exhausted);}
        let target=p.target;
        let m=p.statement;
        let sig=p.signature;
        p.remaining-=1;
        if let Err(e)=Self::verify(&s,m,&sig,now).and_then(|_|self.examine(target)){
            self.cancel()?;
            return Err(e);
        }
        let serial=SEQUENCE.fetch_update(Ordering::Relaxed,Ordering::Relaxed,|v|v.checked_add(1)).map_err(|_|Error::Exhausted)?;
        self.publish(s)?;
        self.trial=Some((serial,now));
        Ok(Permit{serial,image:target})
    }
    pub fn cancel(&mut self)->Result<()>{
        let mut s=self.state()?.clone();
        if s.pending.take().is_none(){return Err(Error::NoTrial);}
        self.publish(s)
    }
    pub fn finish(&mut self,permit:Permit,health:Health,time:Clock)->Result<Disposition>{
        let (serial,start)=self.trial.ok_or(Error::Stale)?;
        if serial!=permit.serial{return Err(Error::Stale);}
        self.trial=None;
        let mut s=self.state()?.clone();
        let p=s.pending.take().ok_or(Error::Stale)?;
        let valid=self.trusted(time).is_ok_and(|now|
            now>start && now-start<=MAX_UPTIME && Self::verify(&s,p.statement,&p.signature,now).is_ok());
        let ready=valid && health.init && health.display && health.input && health.files && health.services
            && permit.image==p.target && health.running==p.target.digest && health.schema==s.schema
            && self.examine(p.target).is_ok();
        if ready{s.good=p.target;}
        self.publish(s)?;
        Ok(if ready{Disposition::Committed}else{Disposition::Reverted})
    }
}

#[cfg(all(test,not(meow_openssl)))]
#[test]
fn no_unverified_path(){
    assert!(matches!(Supervisor::provision([1;32],[2;32],[3;32],1,1,b"baseline"),Err(Error::Unavailable)));
}
