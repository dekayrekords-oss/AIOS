//! Files session for scoped, in-memory mounts. Each place is independently
//! granted. No path concatenation or implicit authority from a row or key.
//! The desktop must separately present and approve an Intent with the broker.
use super::app_surface::{self as ui, Event, Window};
use super::clients::{Endpoint, Error as WindowError, Receipt};
use super::wm::Rect;
use aios_text_render::{PixelFormat, Surface};
use aios_vfs::selected::{Entry, Fault, Folder, Grant, Request, Revision, Right, MAX_ENTRIES, MAX_PAGE};
use alloc::{format, string::{String, ToString}, vec::Vec};

pub const MAX_PLACES:usize=8;
const ROW:usize=26;
const START:usize=78;
const FOOT:usize=44;
const SIDEBAR:usize=154;

pub struct Place<'a> {
    pub service:Request<'a>,
    pub list:Grant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order { Name, Size, Largest }

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Intent {
    None,
    Close,
    Choose { place:usize, list:Grant, item:Entry, right:Right },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notice { Problem(Fault), LostInput, Confirmation, Binary, TooLarge, Empty }

struct Listing {
    place:usize,
    token:Grant,
    folder:Folder,
    rows:Vec<Entry>,
    selected:Option<usize>,
    preview:Option<Grant>,
}

pub struct Files {
    window:Window,
    order:Order,
    active:Option<Listing>,
    // A retained opaque ID lets a refresh find a renamed object. Never
    // reopen by index, leaf text, or a different mount with the same label.
    preferred:Option<Revision>,
    place:usize,
    notice:Option<Notice>,
    pointer_down:bool,
}

fn named(t:&str)->String {
    t.chars().flat_map(|ch| ch.escape_default()).collect()
}

fn visible(area:Rect) -> usize {
    ((area.h as usize).saturating_sub(START + FOOT)/ROW).max(1)
}

fn top(selected:Option<usize>,count:usize,visible:usize)->usize {
    selected.unwrap_or(0).saturating_sub(visible/2).min(count.saturating_sub(visible))
}

fn sort(rows:&mut [Entry], order:Order) {
    rows.sort_unstable_by(|a,b| {
        let name=a.name.cmp(&b.name);
        match order {
            Order::Name=>name,
            Order::Size=>a.revision.bytes.cmp(&b.revision.bytes).then(name),
            Order::Largest=>b.revision.bytes.cmp(&a.revision.bytes).then(name),
        }
    });
}

fn fresh(l:&Listing,places:&mut [Place<'_>])->Result<(),Fault> {
    let place=places.get_mut(l.place).ok_or(Fault::Stale)?;
    if place.list!=l.token || place.service.folder(l.token)?!=l.folder {
        return Err(Fault::Stale);
    }
    Ok(())
}

impl Files {
    pub fn open(app:&mut Endpoint<'_>, rect:Rect, format:PixelFormat)->Result<Self,WindowError> {
        if rect.w<482 || rect.h<222 {return Err(WindowError::Invalid);}
        Ok(Self { window:Window::open(app,rect,"Files",format)?, order:Order::Name, active:None,
            preferred:None, place:0, notice:None, pointer_down:false })
    }
    pub fn receipt(&self)->Receipt { self.window.receipt() }
    pub fn close(self, app:&mut Endpoint<'_>)->Result<(),WindowError> { self.window.close(app) }
    pub fn notice(&self)->Option<Notice> { self.notice }
    pub fn order(&self)->Order { self.order }
    pub fn entries(&self)->&[Entry] { self.active.as_ref().map_or(&[],|a| &a.rows) }
    pub fn selected(&self)->Option<&Entry> {
        let l=self.active.as_ref()?;
        l.rows.get(l.selected?)
    }
    /// A reply applies only to the current pending selection, never a stale row.
    pub fn accepted(&mut self,item:&Entry) {
        if self.notice==Some(Notice::Confirmation) && self.selected()==Some(item) {
            self.notice=None;
        }
    }
    pub fn place(&self)->usize { self.place }
    pub fn location(&self)->Option<&Folder> { self.active.as_ref().map(|a| &a.folder) }

    fn fail(&mut self,reason:Fault) {
        self.active=None;
        self.notice=Some(Notice::Problem(reason));
    }

    /// All-or-nothing list fetch. No partially refreshed rows or stale preview
    /// are usable when access is denied, expires, or the mount goes away.
    pub fn visit(&mut self, places:&mut [Place<'_>], index:usize, mut cancel:impl FnMut()->bool)
        ->Result<(),Fault> {
        let loaded=(|| {
            if places.len()>MAX_PLACES {return Err(Fault::Capacity);}
            let p=places.get_mut(index).ok_or(Fault::Missing)?;
            let folder=p.service.folder(p.list)?;
            let mut rows=Vec::new();
            let mut cursor=None;
            loop {
                let page=p.service.list(p.list,cursor,MAX_PAGE,&mut cancel)?;
                if rows.len()+page.entries.len()>MAX_ENTRIES {return Err(Fault::Capacity);}
                rows.try_reserve(page.entries.len()).map_err(|_|Fault::Capacity)?;
                rows.extend(page.entries);
                let Some(next)=page.more else {break};
                cursor=Some(next);
            }
            sort(&mut rows,self.order);
            let selected=match self.preferred {
                Some(pin) if self.place==index => rows.iter().position(|entry|entry.revision.same_object(pin)),
                _ => (!rows.is_empty()).then_some(0),
            };
            Ok(Listing {place:index,token:p.list,folder,rows,selected,preview:None})
        })();
        match loaded {
            Err(e)=>{ self.fail(e); Err(e) }
            Ok(l)=>{
                self.place=index;
                self.notice=if l.rows.is_empty(){Some(Notice::Empty)}
                    else if l.selected.is_none(){Some(Notice::Problem(Fault::Stale))}else{None};
                if let Some(i)=l.selected {self.preferred=Some(l.rows[i].revision);}
                self.active=Some(l);
                Ok(())
            }
        }
    }

    pub fn preview(&mut self,places:&mut [Place<'_>],read:Grant)->Result<(),Fault> {
        let result=(|| {
            let l=self.active.as_ref().ok_or(Fault::Missing)?;
            fresh(l,places)?;
            let row=l.rows.get(l.selected.ok_or(Fault::Missing)?).ok_or(Fault::Stale)?;
            if row.revision.bytes>4096 { return Err(Fault::Capacity); }
            let doc=places[l.place].service.read(read,row.revision,256,||false)?;
            if core::str::from_utf8(&doc.bytes).is_err() || doc.bytes.contains(&0) {
                return Err(Fault::Invalid);
            }
            Ok(())
        })();
        if let Some(l)=self.active.as_mut(){ l.preview=result.is_ok().then_some(read); }
        self.notice=match result {
            Err(Fault::Invalid)=>Some(Notice::Binary),
            Err(Fault::Capacity)=>Some(Notice::TooLarge),
            Err(e)=>Some(Notice::Problem(e)),
            Ok(())=>None,
        };
        result
    }

    fn choose(&mut self,right:Right)->Intent {
        let Some(l)=self.active.as_ref() else {return Intent::None};
        let Some(row)=self.selected().cloned() else {return Intent::None};
        if right==Right::Replace && row.read_only {
            self.notice=Some(Notice::Problem(Fault::ReadOnly));
            return Intent::None;
        }
        self.notice=Some(Notice::Confirmation);
        Intent::Choose {place:l.place,list:l.token,item:row,right}
    }

    fn select(&mut self,index:usize) {
        if let Some(l)=self.active.as_mut() {
            if let Some(row)=l.rows.get(index) {
                self.preferred=Some(row.revision);
                l.selected=Some(index);
                l.preview=None;
                self.notice=None;
            }
        }
    }

    /// One return-page event per service call. No blocking read or implicit
    /// prompt approval. Background keys, releases and repeats of a held click
    /// cannot open a file.
    pub fn step(&mut self,app:&mut Endpoint<'_>,places:&mut [Place<'_>])->Result<Intent,WindowError> {
        let event=self.window.event(app)?;
        if event==Event::Close {return Ok(Intent::Close);}
        if event==Event::Lost {
            self.pointer_down=true;
            self.notice=Some(Notice::LostInput);
            return Ok(Intent::None);
        }
        if places.len()>MAX_PLACES {self.fail(Fault::Capacity);return Ok(Intent::None);}
        if let Some(l)=&self.active {
            if let Err(e)=fresh(l,places) { self.fail(e);return Ok(Intent::None); }
        }
        let height=visible(self.receipt().area);
        let code=match event {
            Event::Key(code,0) if code<=127 => code as u8,
            Event::Pointer(x,y,buttons)=>{
                let down=buttons&1!=0;
                let press=down && !self.pointer_down;
                self.pointer_down=down;
                if !press {return Ok(Intent::None);}
                let (x,y)=(x as usize,y as usize);
                if y>=START && (y-START)/ROW<height {
                    let row=(y-START)/ROW;
                    if x<SIDEBAR {
                        let at=top(Some(self.place),places.len(),height)+row;
                        if at<places.len() {let _=self.visit(places,at,||false);}
                    } else if let Some(l)=&self.active {
                        let index=top(l.selected,l.rows.len(),height)+row;
                        if l.preview.is_none(){self.select(index);}
                    }
                }
                return Ok(Intent::None);
            }
            _=>return Ok(Intent::None)
        };
        if matches!(code,8|27) {
            if let Some(l)=self.active.as_mut() {
                if l.preview.take().is_none() {self.active=None;}
                self.notice=None;
            } else {return Ok(Intent::Close);}
            return Ok(Intent::None);
        }
        if code==b'r' { let _=self.visit(places,self.place,||false); return Ok(Intent::None); }
        if self.active.is_none() {
            let previous=self.place;
            match code {
                b'j'=>self.place=(self.place+1).min(places.len().saturating_sub(1)),
                b'k'=>self.place=self.place.saturating_sub(1),
                10|13=>{let _=self.visit(places,self.place,||false);}
                _=>{}
            }
            if self.place!=previous && self.active.is_none(){self.preferred=None;}
            return Ok(Intent::None);
        }
        let l=self.active.as_mut().unwrap();
        if l.preview.is_some() {return Ok(Intent::None);}
        match code {
            b's'=>{
                self.order=match self.order {
                    Order::Name=>Order::Size, Order::Size=>Order::Largest, Order::Largest=>Order::Name,
                };
                sort(&mut l.rows,self.order);
                l.selected=self.preferred.and_then(|pin|l.rows.iter().position(|r|r.revision.same_object(pin)));
            }
            b'j'|b'k'|b'f'|b'b'|b'g'|b'G'=>{
                let count=l.rows.len();
                let current=l.selected.unwrap_or(0);
                let last=count.saturating_sub(1);
                let i=match code {
                    b'g'=>0,b'G'=>last,b'b'=>current.saturating_sub(height),
                    b'f'=>(current+height).min(last), b'k'=>current.saturating_sub(1),
                    _=>l.selected.map_or(0,|v|(v+1).min(last)),
                };
                self.select(i);
            }
            b'w'=>return Ok(self.choose(Right::Replace)),
            10|13=>return Ok(self.choose(Right::Read)),
            _=>{}
        }
        Ok(Intent::None)
    }

    /// Resolve the live capabilities on each paint. A preview contains only
    /// an opaque grant between paints, never a retained copy of private text.
    pub fn paint(&mut self, app:&mut Endpoint<'_>, places:&mut [Place<'_>])->Result<(),WindowError> {
        self.paint_backing(app,places,false)
    }
    pub fn paint_backing(&mut self,app:&mut Endpoint<'_>,places:&mut [Place<'_>],mounted:bool)
        ->Result<(),WindowError>{
        if places.len()>MAX_PLACES {self.fail(Fault::Capacity);}
        if let Some(l)=&self.active {
            if let Err(e)=fresh(l,places) { self.fail(e); }
        }
        let mut preview=None;
        if let Some(l)=self.active.as_mut() {
            if let (Some(read),Some(i))=(l.preview,l.selected) {
                match places[l.place].service.read(read,l.rows[i].revision,256,||false) {
                    Ok(d)=>preview=String::from_utf8(d.bytes).ok(),
                    Err(e)=>{l.preview=None; self.notice=Some(Notice::Problem(e));}
                }
            }
        }
        let mut folders=Vec::new();
        for p in places.iter_mut().take(MAX_PLACES) {
            folders.push(p.service.folder(p.list).ok());
        }
        self.window.paint(app, |s| self.draw(s,&folders,preview.as_deref(),mounted))
    }

    fn draw(&self,s:&mut Surface<'_>,places:&[Option<Folder>],body:Option<&str>,mounted:bool) {
        use super::look::Rgb;
        use ui::{
            band,card,frame,text,NIGHT,SIDE,RAIL,ELEVATED,BORDER,BORDER_STRONG,
            SELECT,ACCENT,ACCENT_TEXT,ACCENT_RING,INK,SOFT,MUTED,MINT,OK_SOFT,WARN_SOFT,RED,AMBER,
        };
        let (w,h)=(s.width(),s.height());
        let rows=visible(self.receipt().area);
        let x=SIDEBAR+18;
        let col=w-x-16;
        band(s,0,0,w,h,NIGHT);
        band(s,0,0,SIDEBAR,h,SIDE);
        band(s,SIDEBAR,46,1,h.saturating_sub(46+FOOT),BORDER);
        band(s,0,0,w,46,RAIL);
        band(s,0,46,w,1,BORDER);
        ui::brand(s,16,15);
        text(s,16,58,126,"LOCATIONS",MUTED);
        let place_start=top(Some(self.place),places.len(),rows);
        for (i,p) in places.iter().enumerate().skip(place_start).take(rows) {
            let y=START+(i-place_start)*ROW;
            let chosen=i==self.place;
            if chosen {
                card(s,8,y,SIDEBAR-16,ROW-2,SELECT,ACCENT_RING);
                band(s,9,y+3,3,ROW-8,ACCENT);
            }
            if let Some(folder)=p {
                band(s,18,y+6,5,2,Rgb::rgb(184,107,53));
                band(s,18,y+8,12,9,Rgb::rgb(223,145,78));
                band(s,19,y+8,10,1,Rgb::rgb(246,196,138));
                text(s,38,y+8,104,&named(&folder.name),if chosen{ACCENT_TEXT}else{INK});
            } else {
                text(s,18,y+8,124,"Unavailable",RED);
            }
        }
        if let Some(l)=&self.active {
            let path=format!("Places  /  {}",named(&l.folder.name));
            text(s,x,19,col.saturating_sub(132),&path,INK);
            if l.folder.read_only {
                card(s,w-128,14,116,18,WARN_SOFT,AMBER);
                text(s,w-106,19,80,"READ ONLY",AMBER);
            } else {
                card(s,w-128,14,116,18,OK_SOFT,MINT);
                text(s,w-122,19,104,"SCOPED ACCESS",MINT);
            }
            if let (Some(entry),Some(body))=(self.selected(),body) {
                text(s,x,58,col,&format!("PREVIEW   {}",named(&entry.name)),ACCENT_TEXT);
                band(s,x-8,72,col+8,1,BORDER);
                let preview_rows=(h-START-FOOT)/16;
                for (row,line) in body.lines().take(preview_rows).enumerate() {
                    let safe:String=line.chars().map(|c|if c.is_control(){' '}else{c}).collect();
                    text(s,x,START+row*16,col,&safe,INK);
                }
            } else {
                let sort_order=match self.order {Order::Name=>"NAME  +",Order::Size=>"SIZE  +",Order::Largest=>"SIZE  -"};
                text(s,x,58,col-128,&format!("{}     {} FILES",sort_order,l.rows.len()),MUTED);
                text(s,w-92,58,80,"BYTES",MUTED);
                band(s,x-8,72,col+8,1,BORDER);
                let start=top(l.selected,l.rows.len(),rows);
                for (i,item) in l.rows.iter().enumerate().skip(start).take(rows) {
                    let y=START+(i-start)*ROW;
                    let active=Some(i)==l.selected;
                    if active {
                        card(s,x-8,y,col+8,ROW-2,SELECT,ACCENT_RING);
                        band(s,x-7,y+3,3,ROW-8,ACCENT);
                    }
                    band(s,x+2,y+5,11,13,ELEVATED);
                    frame(s,x+2,y+5,11,13,if active{ACCENT}else{BORDER_STRONG});
                    band(s,x+4,y+9,7,1,if active{ACCENT_TEXT}else{SOFT});
                    band(s,x+4,y+12,5,1,MUTED);
                    band(s,x+4,y+15,6,1,MUTED);
                    text(s,x+23,y+8,col-125,&named(&item.name),INK);
                    text(s,w-92,y+8,76,&item.revision.bytes.to_string(),if active{ACCENT_TEXT}else{SOFT});
                }
            }
        } else {
            text(s,x,19,col,"Places",INK);
            text(s,x,58,col,"SELECT A LOCATION",ACCENT_TEXT);
            text(s,x,START+10,col,"Only approved folders appear here.",SOFT);
            text(s,x,START+34,col,"Enter opens the selected folder.",INK);
        }
        band(s,0,h-FOOT,w,FOOT,RAIL);
        band(s,0,h-FOOT,w,1,BORDER);
        let (status,color)=match self.notice {
            Some(Notice::Problem(Fault::Stale | Fault::Conflict | Fault::Expired))=>("Listing changed or expired. Refresh with a new grant.",AMBER),
            Some(Notice::Problem(Fault::ReadOnly))=>("Read-only mount. Changes are unavailable.",AMBER),
            Some(Notice::Problem(Fault::Cancelled))=>("Listing cancelled. Press R to try again.",SOFT),
            Some(Notice::Problem(_))=>("Folder or file unavailable. Check access.",RED),
            Some(Notice::Confirmation)=>("Waiting for the desktop chooser.",AMBER),
            Some(Notice::LostInput)=>("Input interrupted. Repeat the last action.",AMBER),
            Some(Notice::Empty)=>("This folder is empty.",SOFT),
            Some(Notice::Binary)=>("Preview unavailable for binary data.",AMBER),
            Some(Notice::TooLarge)=>("Preview limit is 4096 bytes.",AMBER),
            None if body.is_some()=>("Preview only. Long lines and files may be clipped.",MINT),
            None if self.active.is_some() && mounted=>("Project volume   /   Saved files",MINT),
            None if self.active.is_some()=>("Local memory   /   Unsaved on disk",SOFT),
            None=>("Choose a folder to start.",SOFT),
        };
        if color!=SOFT {band(s,8,h-36,3,10,color);}
        text(s,16,h-35,w-32,status,color);
        let hint=if body.is_some() {"Backspace  Return to files"}
            else if self.active.is_some() {"J/K Move   S Sort   Enter View   W Edit   Backspace Back"}
            else {"J/K Move   Enter Open   Esc Close"};
        text(s,16,h-17,w-32,hint,INK);
    }
}
