//! A bounded UTF-8 document and a window client. Only the trusted desktop
//! can return a grant in response to a picker request. Drafts are separate
//! from file replacement and never restore an old file capability.
use super::app_surface::{self as ui, Event,Window};
use super::clients::{Endpoint,Error,Receipt};
use super::wm::Rect;
use aios_text_render::{PixelFormat,Surface};
use aios_vfs::selected::{Channel,Fault,Grant,Revision};
use alloc::{format,string::{String,ToString},vec::Vec};

pub const LIMIT:usize=3584;
const HISTORY:usize=16;
pub const SHIFT:u8=1;
pub const CTRL:u8=2;
pub const LEFT:u16=0xf701;
pub const RIGHT:u16=0xf702;
pub const UP:u16=0xf703;
pub const DOWN:u16=0xf704;
pub const HOME:u16=0xf705;
pub const END:u16=0xf706;

#[derive(Clone,Debug,Eq,PartialEq)]
pub struct File {pub name:String, pub revision:Revision}
#[derive(Clone,Copy,Debug,Eq,PartialEq)]
pub enum Issue {
    Storage(Fault), Full, Text, Owner, Pending, Recovery, Changed, Uncertain, Cancelled,
}
impl From<Fault> for Issue {fn from(e:Fault)->Self{Self::Storage(e)}}
type Answer<T>=Result<T,Issue>;

#[derive(Clone,Copy,Debug,Eq,PartialEq)]
pub enum Destination { Replace(Revision), Create }
pub trait Home {
    fn identity(&self)->Answer<Channel>;
    fn read(&mut self, grant:Grant)->Answer<(File,Vec<u8>)>;
    fn draft(&mut self)->Answer<(u64,Option<Vec<u8>>)>;
    fn checkpoint(&mut self, stamp:u64, text:Option<&str>)->Answer<u64>;
    fn store(&mut self, grant:Grant, target:Destination, text:&str)->Answer<File>;
}

#[derive(Clone,Debug,Default,Eq,PartialEq)]
struct Page { text:String, point:usize, anchor:usize, column:Option<usize> }
impl Page {
    fn range(&self)->(usize,usize) {(self.point.min(self.anchor),self.point.max(self.anchor))}
    fn line(&self)->(usize,usize) {
        let p=self.point;
        (self.text[..p].rfind('\n').map_or(0,|i|i+1),self.text[p..].find('\n').map_or(self.text.len(),|i|p+i))
    }
    fn column_at(&self,start:usize,end:usize,n:usize)->usize {
        self.text[start..end].char_indices().nth(n).map_or(end,|(i,_)|start+i)
    }
    fn before(&self)->usize {self.text[..self.point].char_indices().next_back().map_or(0,|(i,_)|i)}
    fn after(&self)->usize {self.point+self.text[self.point..].chars().next().map_or(0,char::len_utf8)}
    fn move_to(&mut self,code:u16,extend:bool) {
        let (a,b)=self.line();
        let (lo,hi)=self.range();
        let wanted=self.column.unwrap_or_else(||self.text[a..self.point].chars().count());
        let at=match code {
            LEFT if !extend && lo!=hi=>lo,
            RIGHT if !extend && lo!=hi=>hi,
            LEFT=>self.before(), RIGHT=>self.after(), HOME=>a, END=>b,
            UP if a>0=>{
                let prev=self.text[..a-1].rfind('\n').map_or(0,|i|i+1);
                self.column_at(prev,a-1,wanted)
            }
            DOWN if b<self.text.len()=>{
                let end=self.text[b+1..].find('\n').map_or(self.text.len(),|j|b+1+j);
                self.column_at(b+1,end,wanted)
            }
            _=>return,
        };
        self.column=matches!(code,UP|DOWN).then_some(wanted);
        self.point=at;
        if !extend { self.anchor=at; }
    }
}

#[derive(Clone,Copy,Debug,Eq,PartialEq)]
pub enum Notice { Ready, Draft, Recovered, Saved, Retained, LostKeys, Failed(Issue) }

pub struct Editor {
    owner:Channel,
    page:Page,
    original:Option<String>,
    file:Option<File>,
    undo:Vec<Page>, redo:Vec<Page>,
    stamp:u64, drafted:Option<String>,
    notice:Notice,
}
fn validate(bytes:&[u8])->Answer<&str> {
    if bytes.len()>LIMIT{return Err(Issue::Full);}
    let s=core::str::from_utf8(bytes).map_err(|_|Issue::Text)?;
    if s.chars().any(|c|c.is_control() && !matches!(c,'\n'|'\r'|'\t')) {return Err(Issue::Text);}
    Ok(s)
}
fn push(stack:&mut Vec<Page>,image:Page) {
    if stack.len()==HISTORY {stack.remove(0);}
    stack.push(image);
}
impl Editor {
    pub fn open(home:&mut impl Home,grant:Option<Grant>)->Answer<Self> {
        let owner=home.identity()?;
        let (stamp,draft)=home.draft()?;
        if draft.is_some(){return Err(Issue::Recovery);}
        let (file,text)=match grant {
            Some(grant)=>{
                let (item,bytes)=home.read(grant)?;
                if bytes.len()!=item.revision.bytes {return Err(Issue::Changed);}
                (Some(item),validate(&bytes)?.to_string())
            }
            None=>(None,String::new()),
        };
        Ok(Self {owner,page:Page{text:text.clone(),..Page::default()},original:Some(text),file,
              undo:Vec::new(),redo:Vec::new(),stamp,drafted:None,notice:Notice::Ready})
    }
    /// Recreate as an unsaved copy. Replacing a file requires reopening its
    /// exact current version. A recovered draft cannot silently overwrite it.
    pub fn recover(home:&mut impl Home)->Answer<Self> {
        let owner=home.identity()?;
        let (stamp,draft)=home.draft()?;
        let text=validate(&draft.ok_or(Issue::Recovery)?)?.to_string();
        Ok(Self{owner,page:Page{point:text.len(),anchor:text.len(),text:text.clone(),column:None},
            original:None,file:None,undo:Vec::new(),redo:Vec::new(),stamp,drafted:Some(text),
            notice:Notice::Recovered})
    }
    pub fn text(&self)->&str {&self.page.text}
    pub fn point(&self)->(usize,usize){(self.page.anchor,self.page.point)}
    pub fn dirty(&self)->bool{self.original.as_ref()!=Some(&self.page.text)}
    pub fn file(&self)->Option<&File>{self.file.as_ref()}
    pub fn notice(&self)->Notice{self.notice}
    pub fn saved_draft(&self)->bool{self.drafted.as_ref()==Some(&self.page.text)}
    fn authenticate(&self,h:&impl Home)->Answer<()> {
        if h.identity()?!=self.owner {return Err(Issue::Owner);}
        Ok(())
    }
    pub fn checkpoint(&mut self,h:&mut impl Home)->Answer<()> {
        let result=(|| {
            self.authenticate(h)?;
            let wanted=self.dirty().then_some(self.page.text.as_str());
            if self.drafted.as_deref()!=wanted {
                self.stamp=h.checkpoint(self.stamp,wanted)?;
                self.drafted=wanted.map(ToString::to_string);
            } else if h.draft()?.0!=self.stamp {return Err(Issue::Changed);}
            self.notice=if self.dirty(){Notice::Draft}else{Notice::Ready};
            Ok(())
        })();
        if let Err(err)=result {self.notice=Notice::Failed(err);}
        result
    }
    fn forget(&mut self,h:&mut impl Home)->Answer<()> {
        self.authenticate(h)?;
        if self.drafted.is_some(){
            self.stamp=h.checkpoint(self.stamp,None)?;
            self.drafted=None;
        }
        Ok(())
    }
    pub fn target(&self,save_as:bool)->Destination {
        if !save_as {
            if let Some(f)=&self.file {return Destination::Replace(f.revision);}
        }
        Destination::Create
    }
    pub fn save(&mut self,h:&mut impl Home,grant:Grant,dest:Destination)->Answer<()> {
        let result=(|| {
            self.authenticate(h)?;
            if let Destination::Replace(r)=dest {
                if self.file.as_ref().map(|f|f.revision)!=Some(r){return Err(Issue::Changed);}
            }
            self.checkpoint(h)?;
            let file=h.store(grant,dest,&self.page.text)?;
            self.file=Some(file);
            self.original=Some(self.page.text.clone());
            self.notice=if self.forget(h).is_err(){Notice::Retained}else{Notice::Saved};
            Ok(())
        })();
        if let Err(err)=result {self.notice=Notice::Failed(err);}
        result
    }
    pub fn select_all(&mut self){ self.page.anchor=0; self.page.point=self.page.text.len(); self.page.column=None; }
    pub fn motion(&mut self,code:u16,extend:bool) {self.page.move_to(code,extend);}
    fn replace(&mut self,lo:usize,hi:usize,data:&str)->Answer<bool> {
        validate(data.as_bytes())?;
        if self.text().len()-(hi-lo)+data.len()>LIMIT {return Err(Issue::Full);}
        if &self.text()[lo..hi]==data {return Ok(false);}
        let mut next=self.page.clone();
        next.text.replace_range(lo..hi,data);
        next.point=lo+data.len();next.anchor=next.point;next.column=None;
        push(&mut self.undo,core::mem::replace(&mut self.page,next));
        self.redo.clear();
        self.notice=Notice::Ready;
        Ok(true)
    }
    pub fn insert(&mut self,data:&str)->Answer<bool> {
        let (lo,hi)=self.page.range();self.replace(lo,hi,data)
    }
    pub fn delete(&mut self,back:bool)->Answer<bool> {
        let (mut lo,mut hi)=self.page.range();
        if lo==hi {if back{lo=self.page.before();}else{hi=self.page.after();}}
        self.replace(lo,hi,"")
    }
    pub fn history(&mut self,redo:bool)->bool {
        let (src,dst)=if redo {(&mut self.redo,&mut self.undo)} else {(&mut self.undo,&mut self.redo)};
        let Some(p)=src.pop() else{return false};
        push(dst,core::mem::replace(&mut self.page,p));
        self.notice=Notice::Ready;
        true
    }
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Intent {None,Choose(Destination),Confirm,Closed,Report(Issue)}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
enum Dialog { Editing, Prompt, Painted, Visible(u64), Picker(Destination), Closed }

pub struct Notes {
    window:Window, editor:Editor, state:Dialog,
}
impl Notes {
    pub fn open(app:&mut Endpoint<'_>,rect:Rect,format:PixelFormat,editor:Editor)->Result<Self,Error> {
        let window=Window::open(app,rect,"Notes",format)?;
        Ok(Self{window,editor,state:Dialog::Editing})
    }
    pub fn receipt(&self)->Receipt {self.window.receipt()}
    pub fn editor(&self)->&Editor {&self.editor}
    pub fn confirming(&self)->bool {
        matches!(self.state,Dialog::Prompt|Dialog::Painted|Dialog::Visible(_))
    }
    pub fn finish(&mut self,h:&mut impl Home,grant:Option<Grant>)->Answer<()> {
        let Dialog::Picker(dest)=self.state else{return Err(Issue::Pending)};
        self.state=Dialog::Editing;
        self.editor.save(h,grant.ok_or(Issue::Cancelled)?,dest)
    }
    pub fn insert(&mut self,h:&mut impl Home,text:&str)->Answer<()> {
        if self.state!=Dialog::Editing{return Err(Issue::Pending);}
        self.editor.authenticate(h)?;
        if self.editor.insert(text)? {self.editor.checkpoint(h)?;}
        Ok(())
    }
    fn picker(&mut self,copy:bool)->Intent {
        let dest=self.editor.target(copy);
        self.state=Dialog::Picker(dest);
        Intent::Choose(dest)
    }
    fn alert(&mut self,e:Issue)->Intent {
        self.editor.notice=Notice::Failed(e);
        Intent::Report(e)
    }
    fn close(&mut self,app:&mut Endpoint<'_>)->Result<Intent,Error> {
        if self.editor.dirty() || self.editor.drafted.is_some(){
            app.confirmation_barrier(self.receipt().input)?;
            self.state=Dialog::Prompt;
            return Ok(Intent::Confirm);
        }
        app.destroy(self.receipt().window)?;
        self.state=Dialog::Closed;
        Ok(Intent::Closed)
    }
    /// The trusted host calls this only after a successful presentation of
    /// the prompt. A paint/damage request by itself never authorizes discard.
    pub fn presented(&mut self,app:&mut Endpoint<'_>)->Result<bool,Error> {
        if self.state!=Dialog::Painted {return Ok(false);}
        let id=self.receipt().input;
        let area=self.receipt().area;
        if area.w<432 || area.h<156 || app.snapshot(id)?[4]&5!=1 {return Ok(false);}
        app.confirmation_barrier(id)?;
        let now=app.snapshot(id)?;
        self.state=Dialog::Visible(u64::from_le_bytes(now[8..16].try_into().unwrap()));
        Ok(true)
    }
    pub fn step(&mut self,app:&mut Endpoint<'_>,h:&mut impl Home)->Result<Intent,Error> {
        if self.state==Dialog::Closed {return Err(Error::Stale);}
        if let Err(e)=self.editor.authenticate(h) {return Ok(self.alert(e));}
        let mut fresh=false;
        if let Dialog::Visible(t)=self.state {
            let now=app.snapshot(self.receipt().input)?;
            let epoch=u64::from_le_bytes(now[8..16].try_into().unwrap());
            // Require exactly one fresh key, with no intervening focus change,
            // overflow, second event, or exhausted epoch.
            fresh=now[4]==1 && epoch!=u64::MAX && t.checked_add(1)==Some(epoch) && now[6..8]==[1,0];
        }
        let event=self.window.event(app)?;
        let (code,mods)=match event {
            Event::None|Event::Pointer(..)=>return Ok(Intent::None),
            Event::Lost=>{
                self.state=Dialog::Editing; self.editor.notice=Notice::LostKeys;
                return Ok(Intent::None);
            }
            Event::Close=>return self.close(app),
            Event::Key(c,m)=>(c,m),
        };
        let key=if code<=127 {(code as u8).to_ascii_lowercase()}else{0};
        if self.state!=Dialog::Editing && code==27 && mods==0 {
            self.state=Dialog::Editing;
            return Ok(Intent::None);
        }
        if self.confirming() {
            if fresh && mods==CTRL {
                if key==b's' {return Ok(self.picker(false));}
                if code==13 {
                    if let Err(e)=self.editor.forget(h) {
                        self.state=Dialog::Editing;
                        return Ok(self.alert(e));
                    }
                    app.destroy(self.receipt().window)?;
                    self.state=Dialog::Closed;
                    return Ok(Intent::Closed);
                }
            }
            self.state=Dialog::Prompt;
            return Ok(Intent::Confirm);
        }
        if matches!(self.state,Dialog::Picker(_)) {return Ok(Intent::None);}
        let changed=if mods==CTRL || mods==(CTRL|SHIFT) {
            match key {
                b's'=>return Ok(self.picker(mods&SHIFT!=0)),
                b'w' if mods==CTRL=>return self.close(app),
                b'a' if mods==CTRL=>{self.editor.select_all();Ok(false)}
                b'z'=>Ok(self.editor.history(mods&SHIFT!=0)),
                b'y' if mods==CTRL=>Ok(self.editor.history(true)),
                _=>Ok(false),
            }
        } else if mods==0 || mods==SHIFT {
            match code {
                LEFT|RIGHT|HOME|END|UP|DOWN=>{self.editor.motion(code,mods==SHIFT);Ok(false)}
                8|127=>self.editor.delete(code==8),
                13=>self.editor.insert("\n"),
                32..=126=>self.editor.insert(&(code as u8 as char).to_string()),
                _=>Ok(false),
            }
        } else {Ok(false)};
        match changed {
            Ok(true)=>if let Err(e)=self.editor.checkpoint(h) {return Ok(self.alert(e));},
            Ok(false)=>{}
            Err(e)=>return Ok(self.alert(e)),
        }
        Ok(Intent::None)
    }
    pub fn paint(&mut self,app:&mut Endpoint<'_>)->Result<(),Error>{
        if self.state==Dialog::Closed{return Err(Error::Stale);}
        self.window.paint(app,|s|self.draw(s))?;
        if self.state==Dialog::Prompt {self.state=Dialog::Painted;}
        Ok(())
    }
    fn draw(&self,s:&mut Surface<'_>) {
        use ui::{
            band,card,text,INK,NIGHT,SIDE,RAIL,ELEVATED,BORDER,BORDER_STRONG,
            SOFT,MUTED,MINT,SELECT,ACCENT,ACCENT_TEXT,WARN_SOFT,DANGER_SOFT,AMBER,RED,
        };
        let (w,h)=(s.width(),s.height());
        band(s,0,0,w,h,NIGHT);
        if w<192 || h<96 {
            text(s,4,4,w.saturating_sub(8),"Resize to edit",AMBER);
            return;
        }
        let e=&self.editor;
        let p=&e.page;
        let (start,_)=p.line();
        let line=p.text[..start].bytes().filter(|&c|c==10).count();
        let col=p.text[start..p.point].chars().count();
        band(s,0,0,w,41,RAIL);
        band(s,0,40,w,1,BORDER);
        ui::brand(s,18,12);
        text(s,126,16,w.saturating_sub(144),"NOTES",ACCENT_TEXT);
        if w>592 {text(s,w-434,16,418,"Ctrl+S  Save   Ctrl+Shift+S  Save as   Ctrl+Z  Undo",SOFT);}
        band(s,0,41,w,39,SIDE);
        band(s,0,79,w,1,BORDER);
        let name=e.file().map_or("Untitled",|f|f.name.as_str());
        text(s,18,56,w.saturating_sub(214),name,INK);
        if e.dirty() {
            card(s,w.saturating_sub(154),51,138,18,WARN_SOFT,AMBER);
            text(s,w.saturating_sub(146),56,124,"Unsaved changes",AMBER);
        }
        let rows=h.saturating_sub(134)/22;
        let cols=w.saturating_sub(94)/8;
        let top=(line+1).saturating_sub(rows);
        let left=(col+1).saturating_sub(cols);
        let (a,b)=p.range();
        let mut offset=0;
        band(s,0,80,50,h.saturating_sub(114),SIDE);
        band(s,50,80,1,h.saturating_sub(114),BORDER);
        for (i,row) in p.text.split('\n').enumerate() {
            if i>=top+rows {break;}
            if i>=top {
                let y=98+22*(i-top);
                if i==line {band(s,51,y-6,w-51,21,RAIL);}
                text(s,6,y,38,&format!("{:4}",i+1),if i==line {ACCENT_TEXT}else{MUTED});
                for (j,(n,c)) in row.char_indices().enumerate().skip(left).take(cols) {
                    let x=68+8*(j-left);
                    if (a..b).contains(&(n+offset)) {band(s,x,y-5,8,19,SELECT);}
                    if c!='\t' && c!='\r' {text(s,x,y,8,&c.to_string(),INK);}
                }
                if offset+row.len()>=a && offset+row.len()<b {
                    let end=row.chars().count();
                    if (left..left+cols).contains(&end) {band(s,68+8*(end-left),y-5,8,19,SELECT);}
                }
                if i==line {band(s,67+(col-left)*8,y-4,2,16,ACCENT);}
            }
            offset+=row.len()+1;
        }
        band(s,0,h-34,w,34,RAIL);
        band(s,0,h-34,w,1,BORDER);
        let (status,color)=match (self.state,e.notice()) {
            (Dialog::Picker(Destination::Create),_)=>("Choose a new name in Files. Esc cancels.",AMBER),
            (Dialog::Picker(_),_)=>("Confirm the revision in Files. Esc cancels.",AMBER),
            (_,Notice::Ready)=>("Ready",SOFT),
            (_,Notice::Draft)=>("Draft saved",MINT),
            (_,Notice::Recovered)=>("Recovered draft. Save as a new file.",AMBER),
            (_,Notice::Saved)=>("Saved",MINT),
            (_,Notice::Retained)=>("File saved. Draft cleanup unconfirmed.",AMBER),
            (_,Notice::LostKeys)=>("Input overflow. Check your edit.",RED),
            (_,Notice::Failed(Issue::Uncertain))=>("Service stopped. Reopen and check the file.",RED),
            (_,Notice::Failed(Issue::Changed | Issue::Storage(Fault::Conflict)))=>("Version changed. Save a new copy.",RED),
            (_,Notice::Failed(Issue::Full | Issue::Storage(Fault::Capacity)))=>("Out of space. Keep this window open.",RED),
            (_,Notice::Failed(_))=>("Operation failed. Check access and retry.",RED),
        };
        if color!=SOFT {band(s,9,h-20,4,6,color);}
        text(s,18,h-21,w.saturating_sub(if w>=660 {272}else{34}),status,color);
        if w>=660 {text(s,w-246,h-21,236,&format!("Ln {}   Col {}    UTF-8",line+1,col+1),SOFT);}
        if self.confirming() && w>=432 && h>=156 {
            let (x,y)=((w-432)/2,(h-144)/2);
            card(s,x,y,432,144,ELEVATED,BORDER_STRONG);
            band(s,x+2,y+1,428,4,AMBER);
            text(s,x+20,y+23,392,"BEFORE YOU CLOSE",AMBER);
            text(s,x+20,y+51,392,"Save changes or discard the private draft?",INK);
            text(s,x+20,y+83,392,"Esc  Keep editing       Ctrl+S  Save",MINT);
            card(s,x+14,y+106,260,18,DANGER_SOFT,RED);
            text(s,x+20,y+111,248,"Ctrl+Enter  Discard and close",RED);
        }
    }
}
