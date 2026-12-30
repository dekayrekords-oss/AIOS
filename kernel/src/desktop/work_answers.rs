//! Opt-in saved-note reader for a trusted desktop owner. A model may rank
//! topics. It never receives a file, a handle, a destination or a command.
//! The host adapter services requests outside the input and paint path.
use super::*;
use core::sync::atomic::{AtomicU64,Ordering};
use desktop_apps::notes_client::File;
use project_reader::{Assist,Evidence,Inspector,Method,Topic};
use work_shell::Permit;

#[cfg(local_link)]
#[path="work_link.rs"]
pub mod link;

const LIMIT:usize=56;
const WAIT:u64=750;
static NEXT:AtomicU64=AtomicU64::new(1);

/// A one-use in-process handoff. Neither type is a wire authentication scheme.
pub struct Question {tag:u64,prompt:String}
pub struct Response {tag:u64,topic:Option<Topic>}
impl Question {
    pub fn prompt(&self)->&str {&self.prompt}
    /// This consumes the original request. The UI does not parse model prose.
    pub fn answer(self,topic:Option<Topic>)->Response {Response{tag:self.tag,topic}}
}
pub enum Event<'a> { Health(&'a [u8]), Take, Return(Response) }
pub enum Outcome { Health(bool), Issued(Question), Accepted, Ignored }

enum Step {
    Write, Waiting{tag:u64,at:u64,taken:bool},
    Results(Evidence,usize), Notice(&'static str),
}
pub(super) struct Lookup {
    file:File, prompt:String, refused:bool, permit:Option<Permit>, step:Step,
    #[cfg(local_link)]
    pending: Option<link::Pending>,
}
fn eligible(desk:&Desk)->Option<&File>{
    if desk.focus()!=Some(App::Notes) || desk.modal(){return None;}
    let edit=desk.editor()?;
    if edit.dirty(){return None;}
    let file=edit.file()?;
    if file.name.is_empty() || file.name.len()>40 ||
        !file.name.bytes().all(|b|b.is_ascii_alphanumeric() || b"_-.".contains(&b)){
        return None;
    }
    Some(file)
}
fn extractive(q:&str)->bool {
    q.eq_ignore_ascii_case("Summarize the selection") || q.eq_ignore_ascii_case("Which tests got slower?")
}
fn projection(topic:Option<Topic>)->Assist{
    // Convert the already correlated label into the inspector's callback ABI.
    // These callbacks never perform inference or receive document content.
    Assist::Local(match topic{
        Some(Topic::Timing)=>|_|Some(Topic::Timing),
        Some(Topic::Energy)=>|_|Some(Topic::Energy),
        Some(Topic::Network)=>|_|Some(Topic::Network),
        Some(Topic::Vision)=>|_|Some(Topic::Vision),
        None=>|_|None,
    })
}
impl Lookup {
    fn refuse(&mut self,message:&'static str){
        #[cfg(local_link)]
        { self.pending=None; }
        self.permit=None;
        self.prompt=String::new();
        self.step=Step::Notice(message);
    }
    fn edit(&mut self,k:u16,m:u8){
        if (k,m)==(8,0){
            if self.refused{self.refused=false;}else{self.prompt.pop();}
        }else if matches!(m,0|SHIFT) && (32..=126).contains(&k) && !self.refused{
            if self.prompt.len()>=LIMIT{self.refused=true;}
            else{self.prompt.push(k as u8 as char);}
        }
    }
    fn resolve(&mut self,v:&mut Vault,via:Assist)->Result<()>{
        let grant=match v.approve(Right::Read,&self.file.name){
            Ok(g)=>g,
            Err(_)=>{self.refuse("Read refused. Reopen this note from Files.");return Ok(());}
        };
        // A synchronous, exclusive read of exactly the revision shown. Nothing
        // survives this block except the on-screen, bounded source excerpts.
        let answer=(||{
            let mut reader=v.inspect().ok()?;
            let mut index=Inspector::default();
            let id=index.add(&mut reader,grant,||false).ok()?;
            if !index.bound(id,grant,self.file.revision){return None;}
            let text=index.ask(&mut reader,id,&self.prompt,via,||false).ok()?;
            if text.location().2!=self.file.name || text.citations().iter().any(|c|
                c.revision()!=self.file.revision || c.source()!=id ||
                !c.quote().bytes().all(|b|(32..=126).contains(&b))){return None;}
            Some(text)
        })();
        v.release(grant).map_err(|_|Stop::Integrity)?;
        if let Some(text)=answer{self.step=Step::Results(text,0);}
        else{self.refuse("Cannot quote this revision reliably. Reopen it or check the text.");}
        Ok(())
    }
    pub(super) fn paint(&self,s:&mut Surface<'_>){
        band(s,164,124,808,482,NIGHT);
        band(s,156,114,808,482,PANEL);
        band(s,156,114,808,4,MINT);
        text(s,192,145,372,"MEOW OS    /    NOTES    /    READ ONLY",MINT);
        text(s,670,145,248,if self.permit.is_some(){"LOCAL TOPIC MODEL"}else{"ON THIS DEVICE"},SOFT);
        draw_text(s,192,177,"Ask this note",INK,2);
        text(s,192,213,728,&format!("Source     {}     /     saved copy, {} bytes",self.file.name,self.file.revision.bytes),INK);
        band(s,192,244,736,53,NIGHT);
        let entry=matches!(self.step,Step::Write);
        let line=if self.prompt.is_empty() && entry {"Type a question or a phrase".into()}
            else{format!("{}{}",self.prompt,if entry{"_"}else{""})};
        text(s,212,266,694,&line,if self.prompt.is_empty(){SOFT}else{INK});
        match &self.step{
            Step::Write=>{
                let local=self.permit.is_some() && !extractive(&self.prompt);
                text(s,192,328,736,if local{"Only your question goes to the local model. Your note stays here."}
                    else{"Search in this saved revision. No request goes to a model."},INK);
                text(s,192,363,736,if local{"Topics      timing    /    vision    /    energy    /    network"}
                    else{"Use exact text, or type:  Summarize the selection"},SOFT);
                text(s,192,401,736,"Results include the original line and byte range. Nothing is edited.",SOFT);
                if self.refused{text(s,192,452,724,"Question too long. Press Backspace to clear the warning.",AMBER);}
                else{text(s,192,452,724,&format!("{} / {} characters",self.prompt.len(),LIMIT),SOFT);}
                band(s,560,511,368,50,SELECT);
                text(s,578,532,336,if local{"Ctrl Enter    Ask and read this note"}
                    else{"Ctrl Enter    Read this note"},MINT);
            }
            Step::Waiting{..}=>{
                text(s,192,339,710,"Waiting for the local topic model...",MINT);
                text(s,192,384,710,"Press Esc to cancel. No file access has been granted.",SOFT);
            }
            Step::Notice(msg)=>text(s,192,346,730,msg,AMBER),
            Step::Results(e,pos)=>{
                let source=match e.method(){
                    Method::Literal=>"Exact text",
                    Method::OpeningLines=>"First nonempty lines",
                    Method::DurationIncrease=>"Longer test times",
                    Method::LocalTopic(Topic::Timing)=>"Local model   /   Timing",
                    Method::LocalTopic(Topic::Vision)=>"Local model   /   Vision",
                    Method::LocalTopic(Topic::Network)=>"Local model   /   Network",
                    Method::LocalTopic(Topic::Energy)=>"Local model   /   Energy",
                    Method::NoModelLiteral=>"No model answer   /   Exact text",
                };
                text(s,192,326,720,source,MINT);
                if let Some(c)=e.citations().get(*pos){
                    let range=c.bytes();
                    let count=e.citations().len();
                    let label=format!("Line {}    /    bytes {}..{}    /    match {} of {}{}",
                        c.line(),range.start,range.end,pos+1,count,if e.more(){"+"}else{""});
                    text(s,192,358,730,&label,SOFT);
                    band(s,192,383,736,126,SIDE);
                    for (i,chunk) in c.quote().as_bytes().chunks(86).enumerate(){
                        if let Ok(line)=core::str::from_utf8(chunk){
                            text(s,212,399+i*17,696,line,INK);
                        }
                    }
                    if count>1{text(s,546,535,380,"J   Next line       K   Previous line",MINT);}
                }else{text(s,192,393,700,"No matching lines in this saved note.",INK);}
            }
        }
        text(s,192,535,255,"Esc    Return to Notes",INK);
        band(s,0,H-46,W,46,SIDE);
        text(s,20,H-27,890,"Notes     /     Read only     /     Esc clears this question and its results.",SOFT);
    }
}

impl Session {
    pub(super) fn start_lookup(&mut self){
        self.invalidate();
        let Some(file)=eligible(&self.desk).cloned() else{
            self.message=Some("Save this note first. Ask works with saved, simple file names.");
            return;
        };
        self.lookup=Some(Lookup{file,prompt:String::new(),refused:false,
            #[cfg(local_link)]
            pending:None,
            permit:self.desk.issue(&self.volume,self.last),step:Step::Write});
    }
    pub(super) fn lookup_key(&mut self,k:u16,m:u8)->Result<bool>{
        if (k,m)==(27,0){
            self.lookup=None;
            self.invalidate();
            return Ok(true);
        }
        let confirmed=(k,m)==(13,CTRL) && self.shown && self.quiet;
        let panel=self.lookup.as_mut().ok_or(Stop::Integrity)?;
        if matches!(panel.step,Step::Write) {
            if confirmed && !panel.refused && !panel.prompt.trim().is_empty() {
                if panel.permit.is_some() && !extractive(&panel.prompt){
                    let tag=NEXT.fetch_update(Ordering::Relaxed,Ordering::Relaxed,|v|v.checked_add(1))
                        .map_err(|_|Stop::Integrity)?;
                    panel.step=Step::Waiting{tag,at:self.last,taken:false};
                }else{
                    panel.permit=None;
                    panel.resolve(&mut self.volume,Assist::Off)?;
                }
            }else{panel.edit(k,m);}
            self.invalidate();
            return Ok(confirmed);
        }
        if let Step::Results(e,pos)=&mut panel.step{
            match (k,m){
                (106,0) if *pos+1<e.citations().len()=>*pos+=1,
                (107,0)=>*pos=pos.saturating_sub(1),
                _=>{}
            }
        }
        Ok(false)
    }
    pub(super) fn lookup_tick(&mut self)->bool{
        let before=(self.desk.local(),self.desk.health(),self.desk.awaiting());
        if self.desk.metrics().is_some() || self.desk.local() || self.desk.awaiting(){
            let _=self.desk.issue(&self.volume,self.last);
        }
        let changed=before!=(self.desk.local(),self.desk.health(),self.desk.awaiting());
        if let Some(panel)=&mut self.lookup{
            if !matches!(panel.step,Step::Notice(_)){
                if eligible(&self.desk)!=Some(&panel.file){
                    panel.refuse("Source changed. Reopen this note before asking again.");
                    return true;
                }
                if panel.permit.as_ref().is_some_and(|p|!self.desk.valid(&self.volume,self.last,p)){
                    panel.refuse("Model permission ended. Return to Notes to use manual search.");
                    return true;
                }
                if matches!(panel.step,Step::Waiting{at,..} if self.last-at>=WAIT){
                    panel.refuse("No reply in time. Cancelled without opening this note.");
                    return true;
                }
            }
        }
        changed
    }

    /// From the supervisor, never from note contents or app input. A host
    /// service must retire its own copy of an issued prompt when cancelled.
    /// Only a successful current paint lets an awaiting request leave.
    pub fn reader_event(&mut self,at:u64,event:Event<'_>,
        send:impl FnOnce(&[u32])->usize)->Result<Outcome>{
        if let Some(e)=self.stop{return Err(e);}
        if self.frames==0{return Err(self.fail(Stop::Integrity));}
        if at<self.last{return Err(self.fail(Stop::Time));}
        self.last=at;
        let mut redraw=self.lookup_tick();
        let mut result=Outcome::Ignored;
        match event{
            Event::Health(bytes)=>{
                result=Outcome::Health(self.desk.refresh(at,bytes));
                self.lookup_tick();
                redraw=true;
            }
            Event::Take=>{
                #[cfg(local_link)]
                let unbound=self.reader_link.is_none();
                #[cfg(not(local_link))]
                let unbound=true;
                if let Some(panel)=&mut self.lookup{
                    if let Step::Waiting{tag,taken,..}=&mut panel.step{
                        if unbound && !*taken && self.shown && !redraw && panel.permit.is_some(){
                            *taken=true;
                            result=Outcome::Issued(Question{tag:*tag,prompt:panel.prompt.clone()});
                        }
                    }
                }
            }
            Event::Return(response)=>{
                if let Some(panel)=&mut self.lookup{
                    if matches!(panel.step,Step::Waiting{tag,taken:true,..} if tag==response.tag) &&
                        panel.permit.is_some() {
                        if let Err(e)=panel.resolve(&mut self.volume,projection(response.topic)){
                            return Err(self.fail(e));
                        }
                        result=Outcome::Accepted;
                        redraw=true;
                    }
                }
            }
        }
        if redraw {self.draw(send).map_err(|e|self.fail(e))?;}
        Ok(result)
    }
    #[cfg(runtime_test)]
    pub fn citations(&self)->Option<(&Evidence,usize)>{
        match &self.lookup.as_ref()?.step{
            Step::Results(e,pos)=>Some((e,*pos)),
            _=>None,
        }
    }
}
