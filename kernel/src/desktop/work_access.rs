//! Trusted keyboard view. Its only constructor borrows the desk exclusively.
//! A screen reader receives a snapshot only after a successful transfer.
//! The session broker must keep that snapshot private to the active principal.
use super::*;
use alloc::string::{String,ToString};
use core::sync::atomic::{AtomicUsize,Ordering};
use desktop_apps::{notes_client::{Notice as State,SHIFT,HOME,END},files_client::Notice as Info};

#[path="access_view.rs"]
mod view;
pub use view::{Scale,Size};

const ARCHIVE:usize=1024;
const PREEDIT:usize=256;
static NEXT:AtomicUsize=AtomicUsize::new(1);

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Role{Launcher,FileList,Editor,Grid,Readout,Switch,Dialog,Composition,Button}
#[derive(Clone,Copy,Debug,Eq,PartialEq)]
pub enum Live{Polite,Alert}
#[derive(Clone,Copy,Debug,Eq,PartialEq)]
pub struct Selection {
    pub anchor_byte:usize,pub focus_byte:usize,
    pub anchor_scalar:usize,pub focus_scalar:usize,
}
#[derive(Clone,Debug,Eq,PartialEq)]
pub struct Action{
    pub role:Role,pub name:&'static str,pub shortcut:&'static str,
    pub requires_chord:bool, code:u16,mods:u8,
}
#[derive(Debug,Eq,PartialEq)]
pub struct Tree {
    pub role:Role,pub name:String,pub value:String,pub selection:Option<Selection>,
    pub actions:Vec<Action>,pub focus:usize,pub modal:bool,pub status:String,pub live:Live,
    pub page:usize,pub pages:usize,
}
impl Tree {
    /// Zero is the primary content. Other indexes refer to one-based actions.
    pub fn focused(&self)->Option<&Action>{self.focus.checked_sub(1).and_then(|i|self.actions.get(i))}
    pub fn announce(&self)->String{
        let mut text=format!("{} / {:?}. {}.",self.name,self.role,self.status);
        if let Some(a)=self.focused(){
            text.push_str(&format!(" {}. Button. {}.",a.name,a.shortcut));
        }else{
            if let Some(s)=self.selection{
                text.push_str(&format!(" Cursor {}. Selection {} to {}.",s.focus_scalar,s.anchor_scalar,s.focus_scalar));
            }
            if !self.value.is_empty(){text.push(' ');text.push_str(&self.value);}
        }
        text
    }
    fn add(&mut self,name:&'static str,hint:&'static str,code:u16,mods:u8){
        self.actions.push(Action{role:Role::Button,name,shortcut:hint,code,mods,
            requires_chord:mods==CTRL && code==13});
    }
    fn set(&mut self,role:Role,name:&str,value:String){
        self.role=role;self.name=String::from(name);self.value=value;
    }
    fn alert(&mut self,notice:&str){self.status=String::from(notice);self.live=Live::Alert;}
}

#[derive(Debug)]
pub struct Ticket(usize);
pub struct Presentation{pub tree:Tree,pub ticket:Ticket}
pub enum Request<'a>{Key(u16,u8),Preedit(&'a str),Commit,Cancel}

pub struct Reader<'a>{
    desk:&'a mut Desk,selected:usize,page:usize,clip:String,preedit:Option<String>,
    geometry:Option<Size>,
    shown:Option<(usize,Vec<Action>,usize)>,feedback:Option<(&'static str,Live)>,
}
impl Desk {
    /// For the trusted shell. Do not hand this capability to client processes.
    pub fn reader(&mut self,h:&impl Cabinet)->Result<Reader<'_>,Fault>{
        self.owner(h)?;
        if self.down{return Err(Fault::Busy);}
        self.invalidate();
        Ok(Reader{desk:self,selected:0,page:usize::MAX,clip:String::new(),preedit:None,
            shown:None,geometry:None,feedback:None})
    }
}
impl Drop for Reader<'_>{
    fn drop(&mut self){self.desk.invalidate();}
}
fn note_problem(state:State)->(&'static str,Live){
    match state{
        State::Ready=>("Ready",Live::Polite),
        State::Draft=>("Draft saved",Live::Polite),
        State::Recovered=>("Recovered draft",Live::Alert),
        State::Saved=>("File saved",Live::Polite),
        State::Retained=>("Check saved draft",Live::Alert),
        State::LostKeys=>("Input lost",Live::Alert),
        State::Failed(Issue::Full)=>("Storage full",Live::Alert),
        State::Failed(Issue::Uncertain)=>("Reopen file",Live::Alert),
        State::Failed(Issue::Changed)=>("File changed",Live::Alert),
        State::Failed(_)=>("Save failed",Live::Alert),
    }
}
fn read_tree(d:&Desk,preedit:Option<&str>,clip:bool,selected:usize,
             feedback:Option<(&'static str,Live)>)->Tree{
    let mut t=Tree{role:Role::Launcher,name:String::from("Workspace"),value:String::new(),
        selection:None,actions:Vec::new(),focus:0,modal:d.modal(),status:String::from("Ready"),
        live:Live::Polite,page:0,pages:1};
    let enter=13;
    if let Some(buffer)=preedit{
        t.modal=true;
        t.set(Role::Composition,"Compose",buffer.to_string());
        t.add("Cancel","Esc",27,0);
        t.add("Insert text","Enter",enter,0);
    }else if d.panel.modal(){
        let label=if d.local(){"Turn off local AI?"}else{"Allow local AI?"};
        t.set(Role::Dialog,"Local inference",label.into());
        t.add("Keep current","Esc",27,0);
        t.add(if d.local(){"Turn off"}else{"Allow locally"},"Ctrl Enter",enter,CTRL);
        t.alert("Session only");
    }else if d.picker.is_some(){
        let label=if matches!(d.picker,Some(Destination::Create)){"New file"}else{"Replace file"};
        t.set(Role::Dialog,"Save destination",label.into());
        t.add("Cancel save","Esc",27,0);
        t.alert("Choose in Files");
    }else if d.canvas.doc.choosing(){
        let (title,value)=match &d.canvas.doc.choice{
            DrawingChoice::Waiting=>("Save drawing","Pick a .pbm name".to_string()),
            DrawingChoice::Create(_,name)=>("Save drawing?",name.clone()),
            _=>("Discard drawing?","Lose unsaved marks".to_string()),
        };
        t.set(Role::Dialog,title,value);
        t.add("Keep drawing","Esc",27,0);
        if matches!(d.canvas.doc.choice,DrawingChoice::Waiting){t.alert("Pick new file");}
        else {
            t.add("Confirm","Ctrl Enter",enter,CTRL);
            t.alert("Confirm or cancel");
        }
    }else if d.text_modal(){
        t.set(Role::Dialog,"Unsaved changes","Discard draft?".into());
        t.add("Keep editing","Esc",27,0);
        t.add("Save","Ctrl S",115,CTRL);
        t.add("Discard draft","Ctrl Enter",enter,CTRL);
        t.alert("Before closing");
    }else{
        match d.focus(){
            Some(App::Notes)=>{
                if let Some(e)=d.editor(){
                    let (a,b)=e.point();
                    t.set(Role::Editor,"Notes",e.text().to_string());
                    t.selection=Some(Selection{anchor_byte:a,focus_byte:b,
                        anchor_scalar:e.text()[..a].chars().count(),focus_scalar:e.text()[..b].chars().count()});
                    let (notice,live)=note_problem(e.notice());t.status=notice.into();t.live=live;
                    t.add("Save","Ctrl S",115,CTRL);
                    t.add("Save as","Ctrl Shift S",115,CTRL|SHIFT);
                    t.add("Select all","Ctrl A",97,CTRL);
                    if a!=b{
                        t.add("Copy","Ctrl C",99,CTRL);
                        t.add("Cut","Ctrl X",120,CTRL);
                    }
                    if clip{t.add("Paste","Ctrl V",118,CTRL);}
                    t.add("Undo","Ctrl Z",122,CTRL);
                    t.add("Redo","Ctrl Y",121,CTRL);
                    for (label,hint,code) in [("Left","Left",LEFT),("Right","Right",RIGHT),
                        ("Previous line","Up",UP),("Next line","Down",DOWN),
                        ("Line start","Home",HOME),("Line end","End",END)]{
                        t.add(label,hint,code,0);
                    }
                    t.add("Backspace","Backspace",8,0);
                    t.add("Delete","Delete",127,0);
                    t.add("Line break","Enter",13,0);
                }
            }
            Some(App::Files)=>{
                if let Some(f)=d.files(){
                    let pick=f.selected();
                    t.set(Role::FileList,"Files",pick.map_or_else(||String::from("Local files"),|r|r.name.clone()));
                    if let Some(i)=pick.and_then(|e|f.entries().iter().position(|n|n==e)){
                        t.status=format!("{} of {}",i+1,f.entries().len());
                    }
                    if f.location().is_some(){
                        if let Some(item)=pick{
                            t.add("Request open","Enter",13,0);
                            if !item.read_only{t.add("Request edit","W",119,0);}
                        }
                        for (name,hint,k) in [("Next item","J",106),("Previous item","K",107),
                            ("Page down","F",102),("Page up","B",98),("First item","G",103),("Sort","S",115)]{
                            t.add(name,hint,k,0);
                        }
                        t.add("Back","Backspace",8,0);
                    }else{t.add("Open folder","Enter",13,0);}
                    t.add("Refresh","R",114,0);
                    match f.notice(){
                        Some(Info::Problem(_))=>t.alert("Check access"),
                        Some(Info::Confirmation)=>t.alert("Check chooser"),
                        Some(Info::LostInput)=>t.alert("Input lost"),
                        Some(Info::Empty)=>t.status="Empty folder".into(),
                        Some(Info::Binary|Info::TooLarge)=>t.alert("No preview"),
                        None=>{}
                    }
                }
            }
            Some(App::Canvas)=>{
                let c=&d.canvas;
                t.set(Role::Grid,"Canvas",format!("Column {} row {} {}",c.x+1,c.y+1,
                    if c.pixels[c.y]&(1<<c.x)!=0{"marked"}else{"empty"}));
                if d.drawings{
                    t.status=if d.tile(App::Canvas).dirty{"Unsaved"}else{"Portable PBM"}.into();
                    t.add("Save new PBM","Ctrl S",115,CTRL);
                }else{t.status="Temporary".into();}
                for (n,k) in [("Left",LEFT),("Right",RIGHT),("Up",UP),("Down",DOWN)]{t.add(n,n,k,0);}
                t.add("Toggle pixel","Space",32,0);
            }
            Some(App::Monitor)=>{
                let value=if let Some(m)=d.metrics(){format!(
                    "CPU {}.{}%  Memory {} / {} MiB  Disk {} / {} MiB free  Files {}  Worker {}",
                    m.cpu/10,m.cpu%10,m.memory,m.total,m.free,m.capacity,m.files,m.worker)
                }else{t.alert("No metrics");"No live data".into()};
                t.set(Role::Readout,"System monitor",value);
            }
            Some(App::Settings)=>{
                t.set(Role::Switch,"Local inference",if d.local(){"Enabled"}else{"Off"}.into());
                if d.health()==Health::Ready{t.add("Review setting","Enter",13,0);}
                else{t.alert("No worker");}
            }
            None=>{t.value="Choose an app".into();}
        }
        for (i,a)in APPS.iter().enumerate(){
            t.add(a.title(),["Alt 1","Alt 2","Alt 3","Alt 4","Alt 5"][i],49+i as u16,ALT);
        }
        if d.order.len()>1{t.add("Switch window","Alt Tab",9,ALT);}
        if d.focus().is_some(){
            t.add("Hide","Alt M",109,ALT);
            t.add("Close","Ctrl W",119,CTRL);
        }
    }
    if let Some(e)=d.notice(){
        t.alert(match e{
            Fault::Transfer=>"Retry display",
            Fault::Clock=>"Time invalid",
            Fault::Busy=>"Choice pending",
            Fault::Service(Issue::Cancelled)=>"Cancelled",
            Fault::Service(Issue::Full)=>"Storage full",
            Fault::Service(Issue::Uncertain)=>"Reopen file",
            Fault::Service(Issue::Changed)=>"File changed",
            _=>"Check access",
        });
    }
    if let Some((label,kind))=feedback{t.status=label.into();t.live=kind;}
    t.focus=selected.min(t.actions.len());
    t
}
impl Reader<'_>{
    fn reset(&mut self){
        self.desk.invalidate();self.shown=None;self.preedit=None;self.clip.clear();
        self.feedback=None;self.selected=0;self.page=usize::MAX;self.geometry=None;
    }
    pub fn disconnect(&mut self,h:&mut impl Cabinet,now:u64)->Result<Effect,Fault>{
        self.reset();
        self.desk.input(h,now,Input::Disconnect)
    }
    pub fn show(&mut self,h:&mut impl Cabinet,now:u64,size:Size,
                send:impl FnOnce(&[u32])->usize)->Result<Presentation,Fault>{
        self.desk.invalidate();
        self.shown=None;
        let serial=NEXT.fetch_update(Ordering::Relaxed,Ordering::Relaxed,|i|i.checked_add(1))
            .map_err(|_|Fault::Transfer)?;
        let mut image=Vec::new();
        image.try_reserve_exact(size.pixels()).map_err(|_|Error::Exhausted)?;
        image.resize(size.pixels(),0u32);
        let mut finished=None;
        let result=self.desk.present_view(h,now,|owner,original|{
            if let Some(d)=owner{
                let mut tree=read_tree(d,self.preedit.as_deref(),!self.clip.is_empty(),self.selected,self.feedback);
                // A page number belongs to a layout, never to a document.
                let page=if self.geometry==Some(size){self.page}else{usize::MAX};
                if !view::paint(&mut image,size,&mut tree,page){return 0;}
                finished=Some(tree);
            }
            // On owner loss the output is a fully blank page, never the last frame.
            if send(&image)==image.len(){original.len()}else{0}
        });
        if let Err(e)=result{self.reset();return Err(e);}
        let tree=finished.ok_or(Fault::Transfer)?;
        self.selected=tree.focus;self.page=tree.page;self.geometry=Some(size);
        self.shown=Some((serial,tree.actions.clone(),tree.pages));
        Ok(Presentation{tree,ticket:Ticket(serial)})
    }

    fn alert<T>(&mut self,e:Fault)->Result<T,Fault>{
        self.feedback=Some((match e{
            Fault::Service(Issue::Text)=>"Invalid text",
            Fault::Service(Issue::Full)=>"Text too long",
            Fault::Service(Issue::Uncertain)=>"Check draft",
            Fault::Service(_)=>"Check storage",
            Fault::Busy=>"Finish choice",
            _=>"Check selection",
        },Live::Alert));
        Err(e)
    }
    fn insert(&mut self,h:&mut impl Cabinet,s:&str)->Result<Effect,Fault>{
        if self.desk.modal() || self.desk.focus()!=Some(App::Notes){return self.alert(Fault::Busy);}
        let Some(Slot{body:Body::Text(notes),..})=&mut self.desk.entries[App::Notes as usize] else{
            return self.alert(Fault::Missing);
        };
        match notes.insert(h,s){
            Ok(())=>Ok(Effect::Received(App::Notes)),
            Err(issue)=>self.alert(issue.into()),
        }
    }
    fn clipboard(&mut self,h:&mut impl Cabinet,k:u16)->Result<Effect,Fault>{
        if k==118{
            if self.clip.is_empty(){return self.alert(Fault::Missing);}
            return self.insert(h,&self.clip.clone());
        }
        let e=self.desk.editor().ok_or(Fault::Missing)?;
        let (a,b)=e.point();
        let selected=&e.text()[a.min(b)..a.max(b)];
        if selected.is_empty(){return self.alert(Fault::Missing);}
        if selected.len()>ARCHIVE{return self.alert(Issue::Full.into());}
        self.clip=selected.into();
        if k==120{self.insert(h,"")}else{
            self.feedback=Some(("Private copy",Live::Polite));
            Ok(Effect::Shell)
        }
    }
    fn commit(&mut self,h:&mut impl Cabinet)->Result<Effect,Fault>{
        let Some(text)=self.preedit.take()else{return self.alert(Fault::Missing);};
        // Never replay a possibly checkpointed commit after an uncertain response.
        self.insert(h,&text)
    }
    pub fn input(&mut self,h:&mut impl Cabinet,now:u64,t:&Ticket,request:Request<'_>)->Result<Effect,Fault>{
        let Some((serial,actions,pages))=self.shown.take() else{return Err(Fault::Conflict);};
        if t.0!=serial {self.reset();return Err(Fault::Conflict);}
        if let Err(e)=self.desk.owner(h){self.reset();return Err(e);}
        let asking=self.desk.panel.modal();
        if !self.desk.panel.tick(now){self.reset();return Err(Fault::Clock);}
        if asking && !self.desk.panel.modal(){self.reset();return Err(Fault::Busy);}
        self.feedback=None;
        self.desk.message=None;
        let before=self.desk.focus();
        let editing=before==Some(App::Notes) && !self.desk.modal();
        let (mut code,mut mods)=match request{
            Request::Key(c,m)=>(c,m),
            Request::Preedit(text)=>{
                if !editing || self.selected!=0{return self.alert(Fault::Busy);}
                if text.len()>PREEDIT{return self.alert(Issue::Full.into());}
                if text.is_empty() || text.chars().any(char::is_control){return self.alert(Issue::Text.into());}
                self.preedit=Some(String::from(text));self.page=usize::MAX;
                return Ok(Effect::Shell);
            }
            Request::Commit=>{
                if self.selected!=0{return self.alert(Fault::Busy);}
                self.selected=0;self.page=usize::MAX;
                return self.commit(h);
            }
            Request::Cancel if !self.desk.modal() && self.preedit.is_none()=>{
                self.selected=0;
                return Ok(Effect::Keep);
            }
            Request::Cancel=>(27,0),
        };
        if mods==ALT && matches!(code,91|93){
            self.page=if code==91{self.page.saturating_sub(1)}else{(self.page+1).min(pages-1)};
            return Ok(Effect::Shell);
        }
        if code==9 && (mods==0 || mods==SHIFT){
            let count=actions.len()+1;
            self.selected=(self.selected+if mods==0{1}else{count-1})%count;
            return Ok(Effect::Shell);
        }
        if (code,mods)==(13,CTRL) && self.selected!=0 && !actions[self.selected-1].requires_chord{
            return self.alert(Fault::Busy);
        }
        let selected=core::mem::take(&mut self.selected);
        self.page=usize::MAX;
        if code==27 && mods==0 {
            if self.preedit.take().is_some(){return Ok(Effect::Keep);}
            if selected!=0 && !self.desk.modal(){return Ok(Effect::Shell);}
        }else if selected!=0 && (code,mods)==(13,0){
            let action=&actions[selected-1];
            if action.requires_chord{
                self.selected=selected;
                self.feedback=Some(("Use Ctrl Enter",Live::Alert));
                return Ok(Effect::Keep);
            }
            code=action.code;mods=action.mods;
            if (code,mods)==(27,0) && self.preedit.take().is_some(){return Ok(Effect::Keep);}
        }
        if self.preedit.is_some(){
            return if (code,mods)==(13,0){self.commit(h)}else{self.alert(Fault::Busy)};
        }
        if editing && mods==CTRL && matches!(code,99|118|120){
            return self.clipboard(h,code);
        }
        if self.desk.modal() && !actions.iter().any(|a|(a.code,a.mods)==(code,mods)){
            return self.alert(Fault::Busy);
        }
        let result=self.desk.input(h,now,Input::Press(code,mods));
        if before!=self.desk.focus() || self.desk.modal() || result.is_err(){ self.clip.clear(); }
        result
    }
}
