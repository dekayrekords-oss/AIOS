//! In-memory implementation of the private Notes Home contract.
//! A service is single-writer, with no exported Broker or arbitrary raw
//! requests. Restart replays stable sectors, never grants, into a new mount.
#![cfg_attr(not(test), no_std)]
extern crate alloc;
use alloc::{string::{String,ToString},vec::Vec};
use aios_vfs::selected::{Broker,Fault,Grant,Right,Channel,Subject,Source::DesktopSelection};
use desktop_apps::{clients::Endpoint, files_client::{Files,Intent,Place}};
use desktop_apps::notes_client::{File,Home,Destination,Issue,LIMIT};
use publication::{Disk,Loss,Options,MAX};

pub const DRAFT:usize=8;
const VOLUME:u64=17;
const HOME:&[u8]=b"Projects";
type Answer<T>=Result<T,Issue>;
pub type Image=Vec<Vec<u8>>;

fn pack(index:usize,user:u64,name:&str,content:Option<&[u8]>)->Answer<Vec<u8>> {
    if name.len()>255 || index>DRAFT || content.map_or(0,<[u8]>::len)>LIMIT {
        return Err(Issue::Full);
    }
    let mut bytes=b"NOTE01".to_vec();
    bytes.extend_from_slice(&user.to_le_bytes());
    bytes.extend_from_slice(&VOLUME.to_le_bytes());
    bytes.extend([index as u8, content.is_some() as u8, name.len() as u8]);
    bytes.extend_from_slice(name.as_bytes());
    bytes.extend_from_slice(content.unwrap_or_default());
    if bytes.len()>MAX {return Err(Issue::Full);}
    Ok(bytes)
}
fn unpack(index:usize,user:u64,bytes:&[u8])->Answer<(String,Option<Vec<u8>>)> {
    if bytes.len()<25 || &bytes[..6]!=b"NOTE01" || bytes[6..14]!=user.to_le_bytes()
        || bytes[14..22]!=VOLUME.to_le_bytes() || bytes[22]!=index as u8 || bytes[23]>1 {
        return Err(Issue::Owner);
    }
    let end=25+bytes[24] as usize;
    let name=core::str::from_utf8(bytes.get(25..end).ok_or(Issue::Text)?)
        .map_err(|_|Issue::Text)?.to_string();
    if bytes.len()-end>LIMIT || (bytes[23]==0 && (bytes.len()!=end || !name.is_empty()))
        || (index==DRAFT && !name.is_empty()) || (index!=DRAFT && bytes[23]==1 && name.is_empty()) {
        return Err(Issue::Text);
    }
    Ok((name,(bytes[23]==1).then(||bytes[end..].to_vec())))
}


// A reviewed revision carries one inverse line edit and its local audit
// in the SAME journal record as the file, never a separately flushed log.
// A regular Notes save remains NOTE01 and expires the inverse.
// MEOWED01 | action | parent generation | review | start | new len |
// inverse len | inverse UTF-8 | one complete NOTE01, including owner.
type Entry=(u8,u64,u64,usize,usize,String);
fn decode_record(index:usize,user:u64,generation:u64,raw:&[u8])
    -> Answer<(String,Option<Vec<u8>>,Option<Entry>)> {
    if !raw.starts_with(b"MEOWED01") {
        let (name,content)=unpack(index,user,raw)?;
        return Ok((name,content,None));
    }
    if raw.len()<31 || index>=DRAFT || !matches!(raw[8],1|2) {return Err(Issue::Text);}
    let parent=u64::from_le_bytes(raw[9..17].try_into().unwrap());
    let review=u64::from_le_bytes(raw[17..25].try_into().unwrap());
    let field=|at:usize|u16::from_le_bytes(raw[at..at+2].try_into().unwrap()) as usize;
    let (start,changed,kept)=(field(25),field(27),field(29));
    if parent==0 || review==0 || parent.checked_add(1)!=Some(generation)
        || kept>512 || changed>512 || raw.len()<31+kept {return Err(Issue::Changed);}
    let prior=core::str::from_utf8(&raw[31..31+kept]).map_err(|_|Issue::Text)?;
    let (name,content)=unpack(index,user,&raw[31+kept..])?;
    let full=core::str::from_utf8(content.as_deref().ok_or(Issue::Text)?).map_err(|_|Issue::Text)?;
    let end=start+changed;
    let now=full.get(start..end).ok_or(Issue::Text)?;
    if now==prior || [now,prior].iter().any(|s|s.chars().any(|c|c.is_control() && c!='\t'))
        || full.len()-changed+kept>LIMIT || (start>0 && full.as_bytes()[start-1]!=10)
        || !(end==full.len() || full[end..].starts_with('\n') || full[end..].starts_with("\r\n")) {
        return Err(Issue::Text);
    }
    Ok((name,content,Some((raw[8],parent,review,start,changed,prior.to_string()))))
}

#[cfg(review_control)]
#[path="review_vault.rs"]
pub mod review;

pub struct Vault {
    user:u64, broker:Broker, caller:Channel, live:bool, disks:Vec<Disk>, generations:Vec<u64>,
    names:Vec<Option<String>>, private:Option<Vec<u8>>, pub space:usize, pub draft_space:usize,
}
impl Vault {
    pub fn seed(user:u64,files:&[(&str,&[u8])])->Answer<Self> {
        if files.len()>DRAFT{return Err(Issue::Full);}
        let mut stable=Vec::new();
        for i in 0..=DRAFT {
            let (name,data)=files.get(i).map_or(("",None),|&(n,d)|(n,Some(d)));
            let bytes=pack(i,user,name,data)?;
            stable.push(Disk::format(Some(&bytes)).stable().to_vec());
        }
        Self::mount(user,&stable)
    }
    pub fn mount(user:u64,images:&Image)->Answer<Self> {
        let size=Disk::format(None).stable().len();
        if images.len()!=DRAFT+1 || images.iter().any(|x|x.len()!=size){return Err(Issue::Text);}
        let mut disks=Vec::new();
        let mut generations=Vec::new();
        let mut names=Vec::new();
        let mut records=Vec::new();
        let mut private=None;
        for (i,stable) in images.iter().enumerate() {
            let mut disk=Disk::from_stable(stable);
            let d=disk.recover().map_err(|_|Issue::Uncertain)?;
            if d.tx.checked_add(1)!=Some(d.generation){return Err(Issue::Changed);}
            let (name,content,_)=decode_record(i,user,d.generation,&d.data.ok_or(Issue::Text)?)?;
            if i==DRAFT {private=content;} else if let Some(data)=content {
                names.push(Some(name.clone()));
                records.push((name,data));
            } else {names.push(None);}
            disk.history.clear();
            disks.push(disk);
            generations.push(d.generation);
        }
        let mut broker=Broker::from_records(VOLUME,HOME,records)?;
        let caller=broker.bind(Subject{user,process:0x10003,service:2,epoch:1})?;
        Ok(Self{user,broker,caller,live:true,disks,generations,names,private,space:MAX,draft_space:MAX})
    }
    pub fn image(&self)->Image {self.disks.iter().map(|d|d.stable().to_vec()).collect()}
    /// Terminal operation. Drop the selected-object broker and in-memory view. Choices, grants
    /// and pending cards are detached before drop. No writes to storage.
    #[cfg(volatile_turn)]
    pub fn retire(mut self) {
        self.live=false;
        self.broker.detach();
    }
    pub fn live(&self)->bool {self.live}
    #[cfg(volatile_turn)]
    /// Aggregate slots only. Private drafts and document contents are excluded.
    pub fn occupancy(&self)->Option<(usize,usize)>{
        (self.live && self.names.len()==DRAFT).then(||
            (self.names.iter().filter(|n|n.is_some()).count(),DRAFT))
    }
    pub fn read_only(&mut self){self.broker.set_read_only(true);}
    pub fn expire(&mut self){self.broker.advance(900).unwrap();}
    pub fn deny(&mut self,g:Grant){self.broker.revoke(g).unwrap();}
    pub fn arm(&mut self,id:usize,n:usize,at:Loss) {self.disks[id].arm(n,at);}
    pub fn count(&self,i:usize)->usize{self.disks[i].history.len()}
    /// In a volatile workspace only, retire the block-operation trace after a
    /// complete client turn. Never rotate an outstanding crash-injection trace.
    #[cfg(volatile_turn)]
    pub fn complete_turn(&mut self)->Answer<usize> {
        self.identity()?;
        if !self.disks.iter().all(Disk::can_trim_trace){return Err(Issue::Pending);}
        let n=self.disks.iter().try_fold(0usize,|s,d|s.checked_add(d.history.len()))
            .ok_or(Issue::Full)?;
        for d in &mut self.disks {d.history.clear();}
        Ok(n)
    }
    #[cfg(volatile_turn)]
    pub fn release(&mut self,grant:Grant)->Answer<()> {
        self.identity()?;
        self.broker.revoke(grant)?;
        Ok(())
    }
    pub fn approve(&mut self,r:Right,name:&str)->Answer<Grant> {
        self.identity()?;
        let card=self.broker.present(DesktopSelection,self.user,self.caller,r,name.as_bytes(),name.len(),900)?;
        Ok(self.broker.approve(DesktopSelection,self.user,&card)?)
    }
    pub fn step(&mut self,f:&mut Files,app:&mut Endpoint<'_>,list:Grant)->Answer<Intent> {
        self.identity()?;
        let place=Place{service:self.broker.request(self.caller),list};
        f.step(app,&mut[place]).map_err(|_|Issue::Pending)
    }
    pub fn selected(&mut self,request:Intent)->Answer<Grant>{
        self.identity()?;
        let Intent::Choose{list,item,right,..}=request else{return Err(Issue::Pending)};
        let card=self.broker.present_listed(DesktopSelection,self.user,self.caller,list,&item,right,800)?;
        if card.selected!=Some(item.revision) || card.leaf.as_ref()!=Some(&item.name) {
            return Err(Issue::Changed);
        }
        Ok(self.broker.approve(DesktopSelection,self.user,&card)?)
    }
    fn publish(&mut self,index:usize,bytes:&[u8],space:usize)->Answer<u64> {
        let disk=&mut self.disks[index];
        let tx=self.generations[index];
        let opt=Options{space,..Default::default()};
        match disk.token().and_then(|t|disk.commit(t,tx,bytes,opt)) {
            Ok(d) if d.tx==tx && d.data.as_deref()==Some(bytes)=>{
                self.generations[index]=d.generation;
                Ok(d.generation)
            }
            _=>{
                self.live=false;
                self.broker.detach();
                Err(Issue::Uncertain)
            }
        }
    }
}
impl Home for Vault {
    fn identity(&self)->Answer<Channel> {
        if !self.live {return Err(Issue::Uncertain);}
        Ok(self.caller)
    }
    fn read(&mut self,g:Grant)->Answer<(File,Vec<u8>)>{
        let id=self.identity()?;
        let mut root=self.broker.request(id);
        let card=root.describe(g,Right::Read)?;
        let revision=card.selected.ok_or(Issue::Changed)?;
        let doc=root.read(g,revision,37,||false)?;
        Ok((File{name:card.leaf.ok_or(Issue::Changed)?,revision:doc.revision},doc.bytes))
    }
    fn draft(&mut self)->Answer<(u64,Option<Vec<u8>>)> {
        self.identity()?;
        Ok((self.generations[DRAFT],self.private.clone()))
    }
    fn checkpoint(&mut self,stamp:u64,text:Option<&str>)->Answer<u64>{
        self.identity()?;
        if self.generations[DRAFT]!=stamp {return Err(Issue::Changed);}
        let bytes=pack(DRAFT,self.user,"",text.map(str::as_bytes))?;
        if bytes.len()>self.draft_space{return Err(Issue::Full);}
        let generation=self.publish(DRAFT,&bytes,self.draft_space)?;
        self.private=text.map(|s|s.as_bytes().to_vec());
        Ok(generation)
    }
    fn store(&mut self,g:Grant,dest:Destination,text:&str)->Answer<File>{
        let id=self.identity()?;
        let (right,expected)=match dest {
            Destination::Create=>(Right::Create,None),
            Destination::Replace(version)=>(Right::Replace,Some(version)),
        };
        let card=self.broker.request(id).describe(g,right)?;
        if card.selected!=expected {return Err(Fault::Conflict.into());}
        let name=card.leaf.ok_or(Issue::Changed)?;
        let index=match dest {
            Destination::Create=>self.names.iter().position(Option::is_none).ok_or(Issue::Full)?,
            Destination::Replace(_)=>self.names.iter().position(|n|n.as_ref()==Some(&name)).ok_or(Issue::Changed)?,
        };
        let payload=pack(index,self.user,&name,Some(text.as_bytes()))?;
        if payload.len()>self.space{return Err(Issue::Full);}
        // No observation or callbacks between private acceptance and the
        // stable publish. Retire the entire root on every uncertain path.
        let revision=self.broker.request(id).save(g,expected,text.as_bytes(),text.len(),false,||false)?;
        self.publish(index,&payload,self.space)?;
        self.names[index]=Some(name.clone());
        Ok(File{name,revision})
    }
}

#[cfg(work_profile)]
impl work_shell::Cabinet for Vault {
    fn directory(&mut self,list:Grant)->Answer<Place<'_>>{
        let id=self.identity()?;
        Ok(Place{service:self.broker.request(id),list})
    }
    fn drawing_target(&mut self,g:Grant)->Answer<String>{
        let id=self.identity()?;
        let card=self.broker.request(id).describe(g,Right::Create)?;
        if card.selected.is_some(){return Err(Issue::Changed);}
        card.leaf.ok_or(Issue::Changed)
    }
}
