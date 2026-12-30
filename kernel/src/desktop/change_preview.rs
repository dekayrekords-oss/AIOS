//! One local edit and its presentation. No execution or filesystem endpoint.
//! The service owns the revision checks, grants and single-use confirmation.
//! A model can suggest one line, never choose the destination or other actions.
#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;

use alloc::{string::{String,ToString},format};
use core::ops::Range;
use core::sync::atomic::{AtomicU64,Ordering};
use decisions::Advice;
use project_reader::{Citation,QUOTE_BYTES};
use desktop_apps::notes_client::LIMIT;
use desktop_apps::app_surface::{brand,band,text,NIGHT,SIDE,PANEL,SELECT,INK,SOFT,MINT,AMBER,RED};
use aios_text_render::Surface;

static NEXT:AtomicU64=AtomicU64::new(1);
pub const MAX_AGE:u64=60_000;
pub const WIDTH:usize=920;
pub const HEIGHT:usize=542;

#[derive(Debug,Copy,Clone,PartialEq,Eq)]
pub enum Problem { Invalid, Expired, Abstain, Limit, Stale, NoChange, Unseen, Unavailable, Unknown }
type Reply<T> = core::result::Result<T,Problem>;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Operation { Substitute, Restore }

#[derive(Clone,Copy)]
pub struct Question { id:u64, start:u64, until:u64 }

impl Question {
    pub fn issue(now:u64)->Reply<Self>{
        let until=now.checked_add(MAX_AGE).ok_or(Problem::Limit)?;
        let id=NEXT.fetch_update(Ordering::Relaxed,Ordering::Relaxed,|n|n.checked_add(1))
            .map_err(|_|Problem::Limit)?;
        Ok(Self{id,start:now,until})
    }
    pub fn request_id(self)->[u8;16] {
        let mut a=*b"MEOWEDIT00000000";
        a[8..].copy_from_slice(&self.id.to_le_bytes());
        a
    }
    pub fn deadline(self)->u64{self.until}
    pub fn id(self)->u64{self.id}
    pub fn check(self,now:u64)->Reply<()>{
        if now<self.start || now>=self.until {Err(Problem::Expired)} else {Ok(())}
    }
    pub fn advice(self,wire:&[u8],now:u64)->Reply<()> {
        self.check(now)?;
        let a=Advice::decode(wire,self.request_id(),self.until,2,now).map_err(|_|Problem::Invalid)?;
        if a.grants_execution() || a.selected!=Some(1) {return Err(Problem::Abstain);}
        Ok(())
    }
}

/// Reject control characters and ambiguous display direction. The ASCII
/// rendering escapes tabs, quotes, backslashes and non-ASCII scalars.
pub fn single(s:&str)->bool {
    s.len()<=QUOTE_BYTES && !s.chars().any(|c| (c.is_control() && c!='\t') ||
        matches!(c,'\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' |
                 '\u{2060}'..='\u{206f}' | '\u{feff}'))
}

pub fn whole(text:&str,r:Range<usize>)->Option<&str>{
    let body=text.get(r.clone())?;
    if r.start!=0 && text.as_bytes().get(r.start-1)!=Some(&b'\n') {return None;}
    let rest=&text[r.end..];
    if !rest.is_empty() && !rest.starts_with('\n') && !rest.starts_with("\r\n") {return None;}
    single(body).then_some(body)
}

#[derive(Debug)]
pub struct Diff {
    operation:Operation,
    line:usize,
    offset:usize,
    removed:String,
    added:String,
    next:String,
}

impl Diff {
    pub fn suggest(text:&str,quote:&Citation,new_line:&str)->Reply<Self> {
        let r=quote.bytes();
        if whole(text,r.clone())!=Some(quote.quote()) {return Err(Problem::Stale);}
        let d=Self::build(Operation::Substitute,text,r,new_line)?;
        if d.line!=quote.line(){return Err(Problem::Stale);}
        Ok(d)
    }

    pub fn undo(text:&str,start:usize,changed:usize,prior:&str)->Reply<Self> {
        let end=start.checked_add(changed).ok_or(Problem::Invalid)?;
        Self::build(Operation::Restore,text,start..end,prior)
    }

    fn build(op:Operation,text:&str,r:Range<usize>,new_line:&str)->Reply<Self> {
        if text.len()>LIMIT || !single(new_line){return Err(Problem::Invalid);}
        let old=whole(text,r.clone()).ok_or(Problem::Stale)?;
        if old==new_line {return Err(Problem::NoChange);}
        if text.len()-old.len()+new_line.len()>LIMIT {return Err(Problem::Limit);}
        let mut next=text.to_string();
        next.replace_range(r.clone(),new_line);
        Ok(Self{operation:op,line:text[..r.start].bytes().filter(|b|*b==10).count()+1,
                offset:r.start,removed:old.to_string(),added:new_line.to_string(),next})
    }

    pub fn line(&self)->usize {self.line}
    pub fn offset(&self)->usize {self.offset}
    pub fn before(&self)->&str {&self.removed}
    pub fn after(&self)->&str {&self.added}
    pub fn result(&self)->&str {&self.next}
    pub fn operation(&self)->Operation {self.operation}
}

fn quoted(v:&str)->String{
    let mut a=String::from("\"");
    a.extend(v.chars().flat_map(|c|c.escape_default()));
    a.push('"');
    a
}

fn segment(s:&str,n:usize,size:usize)->&str{
    let start=n*size;
    if start>=s.len(){""}else{&s[start..s.len().min(start+size)]}
}

/// Pages have a fixed number of ASCII cells. All escaped data is partitioned
/// into complete, ordered pages. The trusted service requires each one.
pub fn paint(s:&mut Surface<'_>,page:usize,folder:&str,name:&str,generation:u64,d:&Diff)
    ->Reply<usize> {
    if s.width()<WIDTH || s.height()<HEIGHT || name.len()>255 || folder.len()>255 {
        return Err(Problem::Unseen);
    }
    const HEAD:usize=103;
    const COL:usize=48;
    const ROWS:usize=7;
    let target=format!("{}/{}",quoted(folder),quoted(name));
    let old=quoted(d.before());
    let new=quoted(d.after());
    let pages=target.len().div_ceil(HEAD*2).max(
        old.len().max(new.len()).div_ceil(COL*ROWS));
    if page>=pages {return Err(Problem::Invalid);}
    let w=s.width();let h=s.height();
    band(s,0,0,w,h,NIGHT);
    band(s,0,0,WIDTH,52,SIDE);
    brand(s,22,18);
    text(s,148,22,400,if d.operation==Operation::Restore {"RESTORE PREVIEW"}else{"REVIEW A SUGGESTED CHANGE"},INK);
    text(s,711,22,190,&format!("LOCAL    PAGE {} / {}",page+1,pages),MINT);
    for i in 0..2 {
        text(s,28,75+i*16,HEAD*8,segment(&target,page*2+i,HEAD),INK);
    }
    text(s,28,118,840,&format!("Line {}     Byte {}     Current revision {}     One complete line",d.line,d.offset,generation),SOFT);
    for (x,label,side,body,color) in [(24,"CURRENT",SIDE,&old,AMBER),(472,"PROPOSED",SELECT,&new,MINT)] {
        band(s,x,152,424,212,PANEL);
        band(s,x,152,424,43,side);
        band(s,x,152,3,43,color);
        text(s,x+18,170,390,label,color);
        for row in 0..ROWS {
            text(s,x+18,212+row*20,COL*8,segment(body,page*ROWS+row,COL),INK);
        }
    }
    text(s,28,389,850,"Exact text in quotes. Escapes show tabs and Unicode. Other lines stay unchanged.",SOFT);
    text(s,28,416,850,if d.operation==Operation::Restore {
        "Restore writes a new revision. It will close this undo record."
    } else {
        "Saving keeps one undo record with this file until the next change."
    },INK);
    band(s,0,460,WIDTH,82,SIDE);
    band(s,24,478,230,44,PANEL);
    text(s,42,496,198,"Esc   Keep current",RED);
    band(s,518,478,378,44,SELECT);
    let action=if page+1<pages {"Right   Review next page"} else if d.operation==Operation::Restore {
        "Ctrl + Enter   Restore as new revision"
    } else {"Ctrl + Enter   Save as new revision"};
    text(s,538,496,342,action,MINT);
    Ok(pages)
}
