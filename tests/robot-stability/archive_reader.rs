//! Deliberately small read-only profile. See ARCHIVE-READER.md.
#![cfg_attr(not(test),no_std)]
extern crate alloc;
use alloc::{vec,vec::Vec,string::String,format,borrow::ToOwned};
use aios_text_render::{PixelFormat,Surface};
use aios_vfs::selected::Grant;
use desktop_apps::{
    app_surface::{Window,Event,band,text,brand,NIGHT,SIDE,PANEL,SELECT,MINT,SOFT,INK,AMBER,RED},
    clients::Endpoint,
    notes_client::{File,Home,UP,DOWN,LEFT,RIGHT,HOME,END,LIMIT},wm::Rect,
};

const MAX_ENTRIES:usize=12;
#[derive(Debug,Copy,Clone,Eq,PartialEq)]
pub enum Fault { Shape, Limit, Name, Duplicate, Checksum, Profile, Access, Surface }
type Result<T>=core::result::Result<T,Fault>;

fn require(v:bool,e:Fault)->Result<()> { if v {Ok(())} else {Err(e)} }
fn take(b:&[u8],start:usize,n:usize)->Result<&[u8]> {
    b.get(start..start.checked_add(n).ok_or(Fault::Shape)?).ok_or(Fault::Shape)
}
fn u16at(b:&[u8],i:usize)->Result<usize>{
    Ok(u16::from_le_bytes(take(b,i,2)?.try_into().map_err(|_|Fault::Shape)?) as usize)
}
fn u32at(b:&[u8],i:usize)->Result<u32>{
    Ok(u32::from_le_bytes(take(b,i,4)?.try_into().map_err(|_|Fault::Shape)?))
}
fn crc(b:&[u8])->u32{
    let mut r=u32::MAX;
    for &c in b {
        r^=u32::from(c);
        for _ in 0..8 { r=(r>>1)^((r&1).wrapping_neg()&0xedb8_8320); }
    }
    !r
}
fn path(raw:&[u8])->Result<&str>{
    let s=core::str::from_utf8(raw).map_err(|_|Fault::Name)?;
    require((1..=64).contains(&raw.len()) && s.split('/').count()<=4,Fault::Name)?;
    for part in s.split('/') {
        let c=part.as_bytes();
        require(!c.is_empty() && c[0].is_ascii_alphanumeric() && !part.ends_with('.') &&
                c.iter().all(|x|x.is_ascii_alphanumeric() || b"_-.".contains(x)),Fault::Name)?;
    }
    Ok(s)
}
fn overlaps(a:&str,b:&str)->bool {
    let n=a.len().min(b.len());
    a[..n].eq_ignore_ascii_case(&b[..n]) &&
        (a.len()==b.len() || a.as_bytes().get(n)==Some(&b'/') || b.as_bytes().get(n)==Some(&b'/'))
}
pub struct Member<'a>{name:&'a str,bytes:&'a [u8]}
impl<'a> Member<'a>{
    pub fn name(&self)->&'a str{self.name}
    pub fn size(&self)->usize{self.bytes.len()}
    pub fn source(&self)->Option<&'a str>{
        let suffix=self.name.rsplit_once('.')?.1;
        if !matches!(suffix,"rs"|"txt"|"md"|"toml") ||
            !self.bytes.iter().all(|&b|matches!(b,b' '..=b'~'|b'\n')) {return None;}
        core::str::from_utf8(self.bytes).ok()
    }
}
pub struct Archive<'a>{entries:Vec<Member<'a>>}
impl<'a> Archive<'a>{
    pub fn members(&self)->&[Member<'a>] {&self.entries}
    pub fn inspect(bytes:&'a [u8])->Result<Self>{
        require((22..=LIMIT).contains(&bytes.len()),Fault::Limit)?;
        let (data,end)=bytes.split_at(bytes.len()-22);
        require(u32at(end,0)?==0x06054b50 && u32at(end,4)?==0 && u16at(end,20)?==0,Fault::Shape)?;
        let count=u16at(end,8)?;
        require(count<=MAX_ENTRIES && count==u16at(end,10)?,Fault::Limit)?;
        let offset=u32at(end,16)? as usize;
        let central=take(data,offset,u32at(end,12)? as usize)?;
        require(central.len()==data.len()-offset,Fault::Shape)?;
        let local=&data[..offset];
        let (mut here,mut there)=(0,0);
        let mut entries=Vec::<Member>::with_capacity(count);
        for _ in 0..count {
            let dir=take(central,there,46)?;
            let file=take(local,here,30)?;
            require(u32at(dir,0)?==0x02014b50 && u32at(file,0)?==0x04034b50 &&
                    u32at(dir,42)? as usize==here && dir[6..30]==file[4..28],Fault::Shape)?;
            require(u16at(dir,4)?==0x0314 && u16at(dir,6)?==20 && u32at(dir,8)?==0 &&
                    dir[30..38]==[0;8] && u16at(file,28)?==0 &&
                    matches!(u32at(dir,38)?,0x81a4_0000|0x8180_0000|0x0180_0000),Fault::Profile)?;
            // No descriptors, variable metadata or compression. Timestamps are opaque.
            let len=u32at(dir,20)? as usize;
            require(len==u32at(dir,24)? as usize,Fault::Profile)?;
            let n=u16at(dir,28)?;
            let raw=take(central,there+46,n)?;
            require(take(local,here+30,n)?==raw,Fault::Shape)?;
            let name=path(raw)?;
            require(!entries.iter().any(|m|overlaps(name,m.name)),Fault::Duplicate)?;
            let payload=take(local,here+30+n,len)?;
            require(crc(payload)==u32at(dir,16)?,Fault::Checksum)?;
            here+=30+n+payload.len();
            there+=46+n;
            entries.push(Member{name,bytes:payload});
        }
        require(here==local.len() && there==central.len(),Fault::Shape)?;
        Ok(Self{entries})
    }
}

#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum Focus { Tree, Code }
#[derive(Debug,PartialEq,Eq)]
pub struct Report {
    pub active:Focus,pub index:usize,pub names:Vec<String>,pub line:usize,
    pub row_count:usize,pub functions:Vec<usize>,pub excerpt:Option<String>,pub gap:bool,
}
pub struct Viewer {
    window:Option<Window>,grant:Grant,selected:File,active:Focus,
    index:usize,line:usize,column:usize,
}
fn declarations(m:Option<&Member<'_>>,rows:&[&str])->Vec<usize> {
    if !m.is_some_and(|f|f.name.ends_with(".rs")){return vec![];}
    rows.iter().enumerate().filter_map(|(i,text)|{
        let code=text.trim_start();
        let candidate=code.strip_prefix("pub ").unwrap_or(code);
        let right=candidate.strip_prefix("fn ")?;
        let first=right.as_bytes().first()?;
        (first.is_ascii_alphabetic() || *first==b'_').then_some(i+1)
    }).collect()
}
impl Viewer {
    pub fn open(app:&mut Endpoint<'_>,home:&mut impl Home,grant:Grant,rect:Rect,fmt:PixelFormat)->Result<Self>{
        let (selected,bytes)=home.read(grant).map_err(|_|Fault::Access)?;
        require(selected.name.ends_with(".zip"),Fault::Profile)?;
        Archive::inspect(&bytes)?;
        let window=Window::open(app,rect,"Project reader",fmt).map_err(|_|Fault::Surface)?;
        Ok(Self{window:Some(window),selected,grant,index:0,line:0,column:0,active:Focus::Tree})
    }
    pub fn close(&mut self,app:&mut Endpoint<'_>)->Result<()>{
        if let Some(w)=self.window.take(){w.close(app).map_err(|_|Fault::Surface)?;}
        Ok(())
    }
    // The host pumps on input, revocation, or a requested refresh. No cached document.
    pub fn step(&mut self,app:&mut Endpoint<'_>,home:&mut impl Home)->Result<Option<Report>>{
        let result=self.turn(app,home);
        if !matches!(result,Ok(Some(_))){self.close(app)?;}
        result
    }
    fn turn(&mut self,app:&mut Endpoint<'_>,home:&mut impl Home)->Result<Option<Report>>{
        let Some(w)=&mut self.window else{return Ok(None)};
        let event=w.event(app).map_err(|_|Fault::Surface)?;
        if matches!(event,Event::Key(27,0)|Event::Close){return Ok(None);}
        let (f,data)=home.read(self.grant).map_err(|_|Fault::Access)?;
        require(self.selected==f,Fault::Access)?;
        let doc=Archive::inspect(&data)?;
        let entries=doc.members();
        let key=match event{Event::Key(k,0)=>k,_=>0};
        let last=entries.len().saturating_sub(1);
        self.index=self.index.min(last);
        if self.active==Focus::Tree {
            let old=self.index;
            self.index=match key{UP=>old.saturating_sub(1),DOWN=>(old+1).min(last),HOME=>0,END=>last,_=>old};
            if old!=self.index {self.line=0;self.column=0;}
        }
        let item=entries.get(self.index);
        let content=item.and_then(Member::source);
        let rows:Vec<&str>=content.map(|c|c.split('\n').collect()).unwrap_or_default();
        let functions=declarations(item,&rows);
        let last_row=rows.len().saturating_sub(1);
        if content.is_none(){self.active=Focus::Tree;}
        match (self.active,key){
            (Focus::Tree,9|13|RIGHT) if content.is_some()=>self.active=Focus::Code,
            (Focus::Code,9)=>self.active=Focus::Tree,
            (Focus::Code,UP)=>self.line=self.line.saturating_sub(1),
            (Focus::Code,DOWN)=>self.line=(self.line+1).min(last_row),
            (Focus::Code,HOME)=>self.line=0,
            (Focus::Code,END)=>self.line=last_row,
            (Focus::Code,LEFT)=>self.column=self.column.saturating_sub(8),
            (Focus::Code,RIGHT)=>self.column+=8,
            (Focus::Code,110|112) if !functions.is_empty()=>{
                self.line=if key==110{
                    functions.iter().find(|&&v| v>self.line+1).copied().unwrap_or(functions[0])
                }else{
                    functions.iter().rev().find(|&&v| v<self.line+1).copied().unwrap_or(functions[functions.len()-1])
                }-1;
                self.column=0;
            }
            _=>{}
        }
        self.line=self.line.min(last_row);
        let excerpt=rows.get(self.line).copied();
        self.column=self.column.min(excerpt.unwrap_or("").len().saturating_sub(1));
        let report=Report{active:self.active,index:self.index,names:entries.iter().map(|e|e.name.to_owned()).collect(),
            line:if content.is_some(){self.line+1}else{0},row_count:rows.len(),functions,
            excerpt:excerpt.map(str::to_owned),gap:matches!(event,Event::Lost)};
        let column=self.column;
        w.paint(app,|s|paint(s,entries,&rows,&report,column)).map_err(|_|Fault::Surface)?;
        Ok(Some(report))
    }
}
fn paint(s:&mut Surface<'_>,items:&[Member<'_>],rows:&[&str],r:&Report,col:usize){
    let (w,h)=(s.width(),s.height());
    band(s,0,0,w,h,NIGHT);
    if w<480 || h<180 {
        text(s,8,12,w.saturating_sub(16),"Project reader  /  enlarge window",AMBER);
        return;
    }
    let sidebar=(w/3).min(272);
    let body=h-84;
    band(s,0,0,w,44,SIDE);
    brand(s,16,12);
    band(s,112,13,1,14,SOFT);
    text(s,128,16,w-304,"PROJECT READER",INK);
    text(s,w-166,16,160,"ZIP   /   READ ONLY",MINT);
    band(s,0,44,sidebar,body,PANEL);
    let labels=(body-40)/24;
    let offset=(r.index+1).saturating_sub(labels);
    let tree=r.active==Focus::Tree;
    text(s,16,61,sidebar-24,&format!("FILES   /   {}",items.len()),if tree{MINT}else{SOFT});
    for (i,e) in items.iter().enumerate().skip(offset).take(labels) {
        let y=84+(i-offset)*24;
        if i==r.index{
            band(s,0,y,sidebar,24,SELECT);
            if tree{band(s,0,y,3,24,MINT);}
        }
        text(s,16,y+8,sidebar-24,e.name,if i==r.index{INK}else{SOFT});
    }
    let x=sidebar+16;
    let available=w-x-12;
    if let Some(m)=items.get(r.index){
        text(s,x,61,available,&format!("{}    /    {} bytes",m.name,m.size()),if tree{SOFT}else{MINT});
        if rows.is_empty(){
            text(s,x,96,available,"Preview unavailable for this file",AMBER);
        }else{
            let count=(body-44)/17;
            let first=(r.line-1).saturating_sub(count/2).min(rows.len().saturating_sub(count));
            for (no,line) in rows.iter().enumerate().skip(first).take(count){
                let y=86+(no-first)*17;
                let chosen=no+1==r.line;
                if chosen {band(s,sidebar,y,w-sidebar,17,if tree{PANEL}else{SELECT});}
                text(s,x,y+4,38,&format!("{:>4}",no+1),if chosen{MINT}else{SOFT});
                let color=if r.functions.contains(&(no+1)){MINT}else if line.trim_start().starts_with("//"){SOFT}else{INK};
                if col>0{text(s,x+40,y+4,8,"<",AMBER);}
                text(s,x+56,y+4,available-56,line.get(col..).unwrap_or(""),color);
            }
        }
    }else{text(s,x,90,available,"Empty archive",SOFT);}
    band(s,0,h-40,w,40,SIDE);
    if r.gap {text(s,16,h-24,w-28,"Input gap   /   repeat command",RED);}
    else {
        let help=if tree{"Up/Down  File    Enter  View    Esc  Close"}else{"Tab  Files    n/p  Function    Esc  Close"};
        text(s,16,h-24,w-184,help,SOFT);
        text(s,w-156,h-24,146,&format!("Line {} / {}",r.line,r.row_count),MINT);
    }
}
