//! Trusted side, instantiated only by the host desktop service. The model
//! gets the challenge and request text. It never gets this endpoint, a
//! grant, a mutable backend reference, or the painted frame token.
use super::*;
use aios_text_render::Surface;
use aios_vfs::selected::Reader;
use change_preview::{paint, Diff, Operation, Problem, Question};
use project_reader::{Citation, Inspector, SourceId};

type Result<T> = core::result::Result<T,Problem>;

#[derive(Copy,Clone,Debug,PartialEq,Eq)]
pub struct Audit {
    pub operation:Operation, pub parent:u64, pub generation:u64, pub request:u64,
}

fn fail(e:Issue)->Problem {
    match e {
        Issue::Uncertain=>Problem::Unknown, Issue::Full=>Problem::Limit,
        Issue::Text=>Problem::Invalid, _=>Problem::Stale,
    }
}

struct Selection {
    owner:Channel, read:Grant, replace:Grant, index:usize, generation:u64,
    draft:u64,
    file:File, body:String, history:Option<Entry>,
}

impl Vault {
    pub fn inspect(&mut self)->Result<Reader<'_>> {
        let c=self.identity().map_err(fail)?;
        Ok(self.broker.request(c).into_reader())
    }

    fn selection(&mut self,read:Grant,replace:Grant)->Result<Selection> {
        let owner=self.identity().map_err(fail)?;
        let (draft,private)=self.draft().map_err(fail)?;
        if private.is_some(){return Err(Problem::Stale);}
        let grant=self.broker.request(owner).describe(replace,Right::Replace)
            .map_err(|_|Problem::Stale)?;
        let (file,bytes)=self.read(read).map_err(fail)?;
        if grant.selected!=Some(file.revision) || grant.leaf.as_ref()!=Some(&file.name) {
            return Err(Problem::Stale);
        }
        let index=self.names.iter().position(|n|n.as_ref()==Some(&file.name)).ok_or(Problem::Stale)?;
        let generation=self.generations[index];
        let mut cold=Disk::from_stable(self.disks[index].stable());
        let d=cold.recover().map_err(|_|Problem::Unknown)?;
        if d.generation!=generation || d.tx.checked_add(1)!=Some(generation) {return Err(Problem::Unknown);}
        let (name,text,history)=decode_record(index,self.user,generation,
            d.data.as_deref().ok_or(Problem::Unknown)?).map_err(fail)?;
        if name!=file.name || text.as_deref()!=Some(bytes.as_slice()) {return Err(Problem::Unknown);}
        Ok(Selection{owner,read,replace,index,generation,file,history,draft,
            body:String::from_utf8(bytes).map_err(|_|Problem::Invalid)?})
    }

    pub fn review_audit(&mut self,read:Grant,replace:Grant)->Result<Option<Audit>> {
        let s=self.selection(read,replace)?;
        Ok(s.history.map(|(tag,parent,request,_,_,_)|Audit{
            operation:if tag==1 {Operation::Substitute} else {Operation::Restore},
            generation:s.generation,parent,request}))
    }

    #[cfg(review_control)]
    pub fn save_receipts(&self)->usize {
        self.broker.recent().filter(|x|x.action==aios_vfs::selected::Action::Save).count()
    }
}

struct Work {
    selected:Selection, source:Option<SourceId>, challenge:Question, last:u64,
    citation:Option<(usize,usize)>, edit:Option<Diff>, page:usize, painted:u64,
}

impl Work {
    fn check(&mut self,v:&mut Vault,idx:&Inspector,now:u64)->Result<()> {
        self.challenge.check(now)?;
        if now<self.last{return Err(Problem::Expired);}
        self.last=now;
        let original=&self.selected;
        if self.source.is_some_and(|id|!idx.bound(id,original.read,original.file.revision)) {
            return Err(Problem::Stale);
        }
        let s=v.selection(original.read,original.replace)?;
        if s.owner!=original.owner || s.index!=original.index || s.generation!=original.generation ||
           s.draft!=original.draft ||
           s.file!=original.file || s.body!=original.body || s.history!=original.history {
            return Err(Problem::Stale);
        }
        Ok(())
    }

    fn commit(self,v:&mut Vault)->Result<Audit> {
        // Called only under the same exclusive borrow as the last check.
        let s=self.selected;
        let edit=self.edit.ok_or(Problem::Unseen)?;
        let old=edit.before();
        let next=edit.result().as_bytes();
        let generation=s.generation.checked_add(1).ok_or(Problem::Limit)?;
        let mut record=b"MEOWED01".to_vec();
        record.push(if edit.operation()==Operation::Restore {2}else{1});
        record.extend_from_slice(&s.generation.to_le_bytes());
        record.extend_from_slice(&self.challenge.id().to_le_bytes());
        for n in [edit.offset(),edit.after().len(),old.len()] {
            record.extend_from_slice(&u16::try_from(n).map_err(|_|Problem::Limit)?.to_le_bytes());
        }
        record.extend_from_slice(old.as_bytes());
        record.extend_from_slice(&pack(s.index,v.user,&s.file.name,Some(next)).map_err(fail)?);
        if record.len()>v.space.min(MAX){return Err(Problem::Limit);}
        let (name,bytes,history)=decode_record(s.index,v.user,generation,&record).map_err(fail)?;
        if name!=s.file.name || bytes.as_deref()!=Some(next) || history.is_none(){
            return Err(Problem::Invalid);
        }
        v.broker.request(s.owner).save(s.replace,Some(s.file.revision),next,next.len(),false,||false)
            .map_err(|_|Problem::Stale)?;
        let published=v.publish(s.index,&record,v.space).map_err(fail)?;
        if published!=generation {return Err(Problem::Unknown);}
        Ok(Audit{operation:edit.operation(),parent:s.generation,generation,request:self.challenge.id()})
    }
}

/// Tokens are private, non-cloneable, single-use and bound to the exact
/// painted page. Only the trusted view gets one after a complete paint.
#[derive(Debug)]
pub struct Painted { request:u64, frame:u64, page:usize, pages:usize }

impl Painted {
    pub fn last(&self)->bool {self.page+1==self.pages}
    pub fn pages(&self)->usize {self.pages}
}

#[derive(Clone,Copy,Debug)]
pub enum Key { Escape, Enter, Next, CtrlEnter }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Outcome { Kept, More, Saved(Audit) }

#[derive(Default)]
pub struct Review { work:Option<Work> }

impl Review {
    pub fn clear(&mut self) {self.work=None;}
    pub fn pending(&self)->bool {self.work.is_some()}

    pub fn invite(&mut self,v:&mut Vault,idx:&Inspector,r:Grant,w:Grant,quote:&Citation,
                  now:u64)->Result<Question> {
        self.clear();
        let selected=v.selection(r,w)?;
        if !idx.bound(quote.source(),r,selected.file.revision) || quote.revision()!=selected.file.revision ||
           selected.body.get(quote.bytes())!=Some(quote.quote()) {return Err(Problem::Stale);}
        let challenge=Question::issue(now)?;
        self.work=Some(Work{selected,source:Some(quote.source()),challenge,last:now,
            citation:Some((quote.bytes().start,quote.bytes().end)),edit:None,page:0,painted:0});
        Ok(challenge)
    }

    pub fn suggest(&mut self,v:&mut Vault,idx:&Inspector,quote:&Citation,
                   wire:&[u8],line:&str,now:u64)->Result<()>{
        let mut w=self.work.take().ok_or(Problem::Stale)?;
        w.check(v,idx,now)?;
        w.challenge.advice(wire,now)?;
        if w.edit.is_some() || w.source!=Some(quote.source()) ||
            w.selected.file.revision!=quote.revision() ||
            w.citation!=Some((quote.bytes().start,quote.bytes().end)) {return Err(Problem::Stale);}
        w.edit=Some(Diff::suggest(&w.selected.body,quote,line)?);
        self.work=Some(w);
        Ok(())
    }

    pub fn restore(&mut self,v:&mut Vault,r:Grant,w:Grant,now:u64)->Result<()> {
        self.clear();
        let s=v.selection(r,w)?;
        let Some((1,_,_,start,len,old))=&s.history else {return Err(Problem::Unavailable);};
        let edit=Diff::undo(&s.body,*start,*len,old)?;
        self.work=Some(Work{selected:s,source:None,challenge:Question::issue(now)?,last:now,
            citation:None,edit:Some(edit),page:0,painted:0});
        Ok(())
    }

    pub fn draw(&mut self,v:&mut Vault,idx:&Inspector,surface:&mut Surface<'_>,now:u64)
        ->Result<Painted> {
        // A refused refresh must not leave the previous sensitive frame.
        surface.clear(0);
        let mut w=self.work.take().ok_or(Problem::Stale)?;
        w.check(v,idx,now)?;
        let d=w.edit.as_ref().ok_or(Problem::Unseen)?;
        let pages=paint(surface,w.page,"Projects",&w.selected.file.name,w.selected.generation,d)?;
        w.painted=w.painted.checked_add(1).ok_or(Problem::Limit)?;
        let p=Painted{request:w.challenge.id(),frame:w.painted,page:w.page,pages};
        self.work=Some(w);
        Ok(p)
    }

    pub fn choose(&mut self,v:&mut Vault,idx:&Inspector,p:Painted,key:Key,now:u64)
        ->Result<Outcome>{
        let mut w=self.work.take().ok_or(Problem::Stale)?;
        if p.request!=w.challenge.id() || p.frame!=w.painted || p.page!=w.page {
            return Err(Problem::Stale);
        }
        if matches!(key,Key::Escape|Key::Enter) {return Ok(Outcome::Kept);}
        w.check(v,idx,now)?;
        match key {
            Key::Next if !p.last()=>{
                w.page+=1;
                self.work=Some(w);
                Ok(Outcome::More)
            }
            Key::CtrlEnter if p.last()=>w.commit(v).map(Outcome::Saved),
            _=>Err(Problem::Unseen),
        }
    }
}
