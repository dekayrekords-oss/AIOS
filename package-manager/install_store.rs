//! Trusted lab broker. A separate trusted checkpoint is mandatory on remount.
//! Host publication uses a disposable F03 medium. One package per owner and
//! namespace. User content survives removal. Packages never run migration code.
use super::{Authority,Checked,Cursor,Error,Hash,Result,Summary,MAX_BUNDLE,digest};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize,Ordering};
use publication::{Disk,Options,MAX};

pub const DATA_LIMIT:usize=512;
static NEXT:AtomicUsize=AtomicUsize::new(1);
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum Change{Install,Upgrade,Remove}
#[derive(Debug)]
pub struct Review {
    pub owner:u64,pub change:Change,pub previous:u64,pub new:Summary,
    pub data_bytes:usize,pub migration:bool,
}
/// Constructed after a trusted shell reports a complete, current presentation.
#[derive(Debug)]
pub struct Decision(usize);

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
struct Stamp{generation:u64,record:Hash}
/// These values belong to the trusted supervisor, separate from the medium.
/// It must persist intent before writing the medium, settle it before success
/// and never serve an older checkpoint even alongside an older valid disk.
#[derive(Clone,Debug)]
pub struct Checkpoint{settled:Stamp,intent:Option<Stamp>}

#[derive(Debug,Clone,PartialEq,Eq)]
struct Record {
    owner:u64,namespace:Hash,floor:u64,ceiling:u32,schema:u32,source:Hash,
    bundle:Vec<u8>,data:Vec<u8>,
}
fn binding(authority:&Authority)->Result<Hash>{
    let mut tag=b"PKROOT01".to_vec();
    tag.extend_from_slice(&authority.key);
    tag.extend_from_slice(&authority.cap.to_le_bytes());
    tag.extend_from_slice(authority.name.as_bytes());
    digest(&tag)
}
impl Record{
    fn pack(&self)->Result<Vec<u8>>{
        if self.data.len()>DATA_LIMIT || self.bundle.len()>MAX_BUNDLE {return Err(Error::Full);}
        let mut out=b"MEOWHOME".to_vec();
        out.extend_from_slice(&self.owner.to_le_bytes());
        out.extend_from_slice(&self.namespace);
        out.extend_from_slice(&self.floor.to_le_bytes());
        out.extend_from_slice(&self.ceiling.to_le_bytes());
        out.extend_from_slice(&self.schema.to_le_bytes());
        out.extend_from_slice(&self.source);
        out.extend_from_slice(&(self.bundle.len()as u16).to_le_bytes());
        out.extend_from_slice(&self.bundle);
        if self.schema==2{
            out.extend_from_slice(b"DATA02");
            out.extend_from_slice(&digest(&self.data)?);
        }else if self.schema!=1{return Err(Error::Migration);}
        out.extend_from_slice(&(self.data.len()as u16).to_le_bytes());
        out.extend_from_slice(&self.data);
        if out.len()>MAX{return Err(Error::Full);}
        Ok(out)
    }
    fn parse(bytes:&[u8],policy:&Authority,owner:u64)->Result<Self>{
        let mut c=Cursor(bytes);
        if c.bytes(8)?!=b"MEOWHOME" || u64::from_le_bytes(c.array()?)!=owner || owner==0 {
            return Err(Error::Owner);
        }
        let namespace=c.array()?;
        if namespace!=binding(policy)? {return Err(Error::Origin);}
        let floor=u64::from_le_bytes(c.array()?);
        let ceiling=u32::from_le_bytes(c.array()?);
        let schema=u32::from_le_bytes(c.array()?);
        let source:Hash=c.array()?;
        let n=u16::from_le_bytes(c.array()?)as usize;
        if n>MAX_BUNDLE || ceiling & !policy.cap!=0{return Err(Error::Format);}
        let bundle=c.bytes(n)?.to_vec();
        let integrity=match schema{
            1=>None,
            2 if c.bytes(6)?==b"DATA02"=>Some(c.array::<32>()?),
            _=>return Err(Error::Migration),
        };
        let size=u16::from_le_bytes(c.array()?)as usize;
        if size>DATA_LIMIT || c.0.len()!=size{return Err(Error::Format);}
        let data=c.bytes(size)?.to_vec();
        if let Some(check)=integrity{if digest(&data)?!=check{return Err(Error::Integrity);}}
        if bundle.is_empty(){
            if source!=[0;32] || (floor==0 && (ceiling!=policy.cap || schema!=1)){
                return Err(Error::Integrity);
            }
        }else{
            let verified=policy.verify(&bundle,source)?;
            let s=verified.summary();
            if (s.version,s.schema,s.rights)!=(floor,schema,ceiling){return Err(Error::Integrity);}
        }
        let record=Self{owner,namespace,floor,ceiling,schema,source,bundle,data};
        if record.pack()?!=bytes{return Err(Error::Format);}
        Ok(record)
    }
}

struct Proposed{ticket:usize,bytes:Vec<u8>,next:Stamp}
pub struct Store{
    policy:Authority,owner:u64,anchor:Checkpoint,disk:Disk,current:Option<Record>,
    pending:Option<Proposed>,
}

impl Store{
    /// For a freshly provisioned empty namespace, never a recovery fallback.
    pub fn empty(policy:Authority,owner:u64,data:&[u8])->Result<Self>{
        if owner==0{return Err(Error::Owner);}
        if data.len()>DATA_LIMIT{return Err(Error::Full);}
        let r=Record{owner,namespace:binding(&policy)?,floor:0,ceiling:policy.cap,schema:1,
            source:[0;32],bundle:Vec::new(),data:data.to_vec()};
        let raw=r.pack()?;
        let anchor=Checkpoint{settled:Stamp{generation:1,record:digest(&raw)?},intent:None};
        let mut s=Self{owner,policy,anchor,disk:Disk::format(Some(&raw)),current:None,pending:None};
        s.reconcile()?;
        Ok(s)
    }
    pub fn mount(policy:Authority,owner:u64,anchor:Checkpoint,media:&[u8])->Result<Self>{
        if media.len()!=19*512{return Err(Error::Format);}
        let mut s=Self{owner,policy,anchor,disk:Disk::from_stable(media),current:None,pending:None};
        s.reconcile()?;
        Ok(s)
    }
    pub fn checkpoint(&self)->Checkpoint{self.anchor.clone()}
    pub fn medium(&self)->&[u8]{self.disk.stable()}
    fn settled(&self)->Result<&Record>{self.current.as_ref().ok_or(Error::Recovery)}
    pub fn installed(&self)->Result<Option<Checked<'_>>>{
        let r=self.settled()?;
        if r.bundle.is_empty(){return Ok(None);}
        self.policy.verify(&r.bundle,r.source).map(Some)
    }
    pub fn generation(&self)->Result<u64>{self.settled()?;Ok(self.anchor.settled.generation)}
    pub fn floor(&self)->Result<u64>{Ok(self.settled()?.floor)}
    pub fn data(&self)->Result<&[u8]>{Ok(&self.settled()?.data)}
    pub fn schema(&self)->Result<u32>{Ok(self.settled()?.schema)}
    pub fn name(&self)->&str{&self.policy.name}
    pub fn cancel(&mut self){self.pending=None;}
    pub fn reconcile(&mut self)->Result<()>{
        self.cancel();
        self.current=None;
        let doc=self.disk.recover().map_err(|_|Error::Recovery)?;
        let raw=doc.data.ok_or(Error::Recovery)?;
        let live=Stamp{generation:doc.generation,record:digest(&raw)?};
        if doc.tx.checked_add(1)!=Some(live.generation) ||
           (live!=self.anchor.settled && Some(live)!=self.anchor.intent){
            return Err(Error::Rollback);
        }
        let next=Record::parse(&raw,&self.policy,self.owner)?;
        self.anchor=Checkpoint{settled:live,intent:None};
        self.current=Some(next);
        Ok(())
    }
    fn present(&mut self,next:Record,change:Change,summary:Summary,show:impl FnOnce(&Review)->bool)->Result<Decision>{
        let prev=self.settled()?;
        let bytes=next.pack()?;
        if Record::parse(&bytes,&self.policy,self.owner)?!=next{return Err(Error::Migration);}
        let stamp=Stamp{generation:self.anchor.settled.generation.checked_add(1).ok_or(Error::Full)?,
                        record:digest(&bytes)?};
        let card=Review{owner:self.owner,change,previous:prev.floor,new:summary,
            data_bytes:next.data.len(),migration:next.schema!=prev.schema};
        let ticket=NEXT.fetch_update(Ordering::Relaxed,Ordering::Relaxed,|n|n.checked_add(1)).map_err(|_|Error::Full)?;
        if !show(&card){return Err(Error::Stale);}
        self.pending=Some(Proposed{ticket,bytes,next:stamp});
        Ok(Decision(ticket))
    }
    pub fn preview(&mut self,blob:&[u8],source:Hash,show:impl FnOnce(&Review)->bool)->Result<Decision>{
        self.cancel();
        let r=self.settled()?;
        let s=self.policy.verify(blob,source)?.summary;
        if s.version<=r.floor{return Err(Error::Rollback);}
        // A removed application retains both the version floor and the most
        // recent rights ceiling. A right withdrawn by an update stays withdrawn.
        if s.rights & !r.ceiling!=0{return Err(Error::Permission);}
        if s.schema<r.schema || s.schema>r.schema+1{return Err(Error::Migration);}
        let mut proposed=r.clone();
        proposed.source=s.source;
        proposed.bundle=blob.to_vec();
        proposed.floor=s.version;
        proposed.ceiling=s.rights;
        proposed.schema=s.schema;
        let change=if r.bundle.is_empty(){Change::Install}else{Change::Upgrade};
        self.present(proposed,change,s,show)
    }
    pub fn preview_removal(&mut self,show:impl FnOnce(&Review)->bool)->Result<Decision>{
        self.cancel();
        let summary=self.installed()?.ok_or(Error::Missing)?.summary;
        let mut next=self.settled()?.clone();
        next.bundle.clear();
        next.source=[0;32];
        self.present(next,Change::Remove,summary,show)
    }
    /// Only call after a distinct affirmative reply on the same trusted seat.
    pub fn confirm(&mut self,ticket:Decision)->Result<()>{
        let plan=self.pending.take().ok_or(Error::Stale)?;
        if ticket.0!=plan.ticket{return Err(Error::Stale);}
        self.settled()?;
        let t=self.disk.token().map_err(|_|Error::Recovery)?;
        self.anchor.intent=Some(plan.next);
        self.current=None;
        let applied=self.disk.commit(t,self.anchor.settled.generation,&plan.bytes,Options::default());
        match applied{
            Ok(d) if d.generation==plan.next.generation && d.data.as_ref()==Some(&plan.bytes)=>{
                self.reconcile()?;
                if self.anchor.settled!=plan.next{self.current=None;return Err(Error::Recovery);}
                Ok(())
            }
            _=>Err(Error::Recovery),
        }
    }
    #[cfg(test)]
    pub(crate) fn interrupt(&mut self,at:usize,how:publication::Loss){self.disk.arm(at,how);}
    #[cfg(test)]
    pub(crate) fn history(&self)->usize{self.disk.history.len()}
}
