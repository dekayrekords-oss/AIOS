//! Opt-in, local project evidence. The index stores offsets and an opaque
//! grant. No document content or answer is sent to the world/robot bus.
//! The caller owns the visible answer and clears it on removal/lock. Each
//! jump revalidates both index membership and the selected file object.
#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;
use alloc::{string::{String, ToString}, vec::Vec};
use core::sync::atomic::{AtomicU64,Ordering};
use aios_vfs::selected::{Card, Document, Fault, Grant, Reader, Revision};

pub const SOURCES: usize = 4;
pub const LINES: usize = 1024;
pub const QUOTES: usize = 8;
pub const QUOTE_BYTES: usize = 512;
pub const QUERY_BYTES: usize = 192;
const CHUNK: usize = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Access(Fault), Stale, Cancelled, Unsupported, Limit, InvalidQuery, BadJump,
}

impl From<Fault> for Error {
    fn from(f: Fault) -> Self {
        match f {
            Fault::Conflict | Fault::Stale | Fault::Missing => Self::Stale,
            Fault::Cancelled => Self::Cancelled,
            _ => Self::Access(f),
        }
    }
}

type Result<T> = core::result::Result<T, Error>;
static NEXT: AtomicU64 = AtomicU64::new(1);

/// A local cursor, never a filesystem credential.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SourceId(u64);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Row { start:u32, limit:u32 }

struct Source {
    id: SourceId, selected: Grant, version: Revision, rows: Vec<Row>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Topic { Timing, Vision, Energy, Network }

impl Topic {
    fn prefix(self) -> &'static str {
        match self {
            Self::Timing => "timing:", Self::Vision => "vision:",
            Self::Energy => "energy:", Self::Network => "network:",
        }
    }
}

/// A local classifier can suggest one fixed label. It only sees the
/// user's question. It cannot supply a pathname, excerpt or operation.
#[derive(Clone, Copy)]
pub enum Assist { Off, Local(fn(&str) -> Option<Topic>) }

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Method { Literal, OpeningLines, DurationIncrease, LocalTopic(Topic), NoModelLiteral }

#[derive(Debug, Eq, PartialEq)]
pub struct Citation {
    source: SourceId,
    revision: Revision,
    line: usize,
    row: Row,
    text: String,
}

impl Citation {
    pub fn line(&self) -> usize { self.line }
    pub fn bytes(&self) -> core::ops::Range<usize> { self.row.start as usize..self.row.limit as usize }
    pub fn quote(&self) -> &str { &self.text }
    pub fn revision(&self) -> Revision { self.revision }
    pub fn source(&self) -> SourceId { self.source }
}

#[derive(Debug, Eq, PartialEq)]
pub struct Evidence {
    volume: u64, folder: String, leaf: String, method: Method,
    citations:Vec<Citation>, more:bool,
}

impl Evidence {
    pub fn location(&self) -> (u64,&str,&str) { (self.volume,&self.folder,&self.leaf) }
    pub fn method(&self) -> Method { self.method }
    pub fn citations(&self) -> &[Citation] { &self.citations }
    pub fn more(&self) -> bool { self.more }
    pub fn abstained(&self) -> bool { self.citations.is_empty() }
}

fn poll(cancel:&mut impl FnMut()->bool) -> Result<()> {
    if cancel() {Err(Error::Cancelled)} else {Ok(())}
}

fn unsuitable(c:char) -> bool {
    (c.is_control() && c!='\t') || matches!(c, '\u{061c}'|'\u{200b}'..='\u{200f}'|
        '\u{2028}'..='\u{202e}'|'\u{2060}'..='\u{206f}'|'\u{feff}')
}

fn range(row:Row, bytes:&[u8]) -> Result<&str> {
    let raw=bytes.get(row.start as usize..row.limit as usize).ok_or(Error::Stale)?;
    core::str::from_utf8(raw).map_err(|_|Error::Unsupported)
}

fn index(bytes:&[u8], cancel:&mut impl FnMut()->bool) -> Result<Vec<Row>> {
    let mut rows=Vec::new();
    rows.try_reserve_exact(LINES).map_err(|_|Error::Limit)?;
    let mut start=0;
    for pos in 0..=bytes.len() {
        if pos%CHUNK==0 {poll(cancel)?;}
        let at=bytes.get(pos);
        if at.is_some() && at!=Some(&b'\n') {continue;}
        if start==bytes.len() {break;}
        if rows.len()==LINES {return Err(Error::Limit);}
        let mut limit=pos;
        if at.is_some() && pos>start && bytes[pos-1]==b'\r' { limit-=1; }
        if limit-start>QUOTE_BYTES {return Err(Error::Limit);}
        let row=Row{start:start as u32,limit:limit as u32};
        if range(row,bytes)?.chars().any(unsuitable) {return Err(Error::Unsupported);}
        rows.push(row);
        start=pos+1;
    }
    poll(cancel)?;
    Ok(rows)
}

fn increased(line:&str) -> bool {
    // Recognize only "bench NAME BEFORE AFTER us" with unsigned numbers.
    let mut fields=line.split_ascii_whitespace();
    let (Some("bench"),Some(id),Some(old),Some(new),Some("us"),None)=(
        fields.next(),fields.next(),fields.next(),fields.next(),fields.next(),fields.next()
    ) else {return false;};
    let number=|s:&str| if s.bytes().all(|b|b.is_ascii_digit()) {s.parse::<u64>().ok()} else {None};
    id.bytes().all(|b|b.is_ascii_alphanumeric() || b"-_.".contains(&b)) &&
        matches!((number(old),number(new)),(Some(x),Some(y)) if y>x)
}

fn method(q:&str, assist:Assist) -> Method {
    if q.eq_ignore_ascii_case("Which tests got slower?") {return Method::DurationIncrease;}
    if q.eq_ignore_ascii_case("Summarize the selection") {return Method::OpeningLines;}
    match assist {
        Assist::Off => Method::Literal,
        Assist::Local(f) => f(q).map_or(Method::NoModelLiteral,Method::LocalTopic),
    }
}

fn read(reader:&mut Reader<'_>, grant:Grant, expected:Option<Revision>,
        cancel:&mut impl FnMut()->bool) -> Result<(Card,Document)> {
    poll(cancel)?;
    let card=reader.selected(grant)?;
    let current=card.selected.ok_or(Error::Stale)?;
    if expected.is_some_and(|v|v!=current) {return Err(Error::Stale);}
    let doc=reader.read(grant,current,&mut *cancel)?;
    if current!=doc.revision || current.bytes!=doc.bytes.len() {return Err(Error::Stale);}
    poll(cancel)?;
    Ok((card,doc))
}

#[derive(Default)]
pub struct Inspector { sources: Vec<Source> }

impl Inspector {
    pub fn count(&self) -> usize {self.sources.len()}
    pub fn retained_bytes(&self) -> usize {
        self.sources.capacity()*core::mem::size_of::<Source>()+
            self.sources.iter().map(|s|s.rows.capacity()*core::mem::size_of::<Row>()).sum::<usize>()
    }

    fn resolve(&self,id:SourceId) -> Result<&Source> {
        self.sources.iter().find(|s|s.id==id).ok_or(Error::Stale)
    }

    pub fn add(&mut self,reader:&mut Reader<'_>,selected:Grant,
               mut cancel:impl FnMut()->bool) -> Result<SourceId> {
        if self.count()>=SOURCES {return Err(Error::Limit);}
        let (_,doc)=read(reader,selected,None,&mut cancel)?;
        if self.sources.iter().any(|s|s.version.same_object(doc.revision)) {
            return Err(Error::Access(Fault::Conflict));
        }
        let rows=index(&doc.bytes,&mut cancel)?;
        self.sources.try_reserve_exact(1).map_err(|_|Error::Limit)?;
        let id=SourceId(NEXT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |i|i.checked_add(1))
            .map_err(|_|Error::Limit)?);
        self.sources.push(Source{id,selected,version:doc.revision,rows});
        Ok(id)
    }

    /// Compare a trusted editor's previously selected handle. Does not
    /// export a grant or replace a fresh broker check at commit time.
    pub fn bound(&self,id:SourceId,grant:Grant,rev:Revision)->bool {
        self.resolve(id).is_ok_and(|s|s.selected==grant && s.version==rev)
    }

    pub fn remove(&mut self,id:SourceId) -> bool {
        let Some(i)=self.sources.iter().position(|s|s.id==id) else {return false;};
        self.sources.swap_remove(i);
        if self.sources.is_empty() {self.clear();}
        true
    }
    pub fn clear(&mut self) {self.sources=Vec::new();}

    /// Every query obtains a new validated read. The summary consists of
    /// the first three nonempty lines verbatim, never generated assertions.
    pub fn ask(&self, reader:&mut Reader<'_>,id:SourceId,question:&str,assist:Assist,
               mut cancel:impl FnMut()->bool) -> Result<Evidence> {
        if question.len()>QUERY_BYTES || question.trim().is_empty() ||
           question.chars().any(unsuitable) {return Err(Error::InvalidQuery);}
        let source=self.resolve(id)?;
        let (card,doc)=read(reader,source.selected,Some(source.version),&mut cancel)?;
        let method=method(question,assist);
        poll(&mut cancel)?;
        let cap=if method==Method::OpeningLines {3} else {QUOTES};
        let mut evidence=Evidence{volume:card.volume,folder:card.folder,
            leaf:card.leaf.ok_or(Error::Stale)?,citations:Vec::new(),method,more:false};
        evidence.citations.try_reserve_exact(cap).map_err(|_|Error::Limit)?;
        for (i,&row) in source.rows.iter().enumerate() {
            poll(&mut cancel)?;
            let line=range(row,&doc.bytes)?;
            let found=match method {
                Method::OpeningLines=>!line.trim().is_empty(),
                Method::Literal | Method::NoModelLiteral=>line.contains(question),
                Method::DurationIncrease=>increased(line),
                Method::LocalTopic(topic)=>line.starts_with(topic.prefix()),
            };
            if found {
                if evidence.citations.len()==cap {evidence.more=true; break;}
                evidence.citations.push(Citation{source:id,revision:doc.revision,line:i+1,
                    row,text:line.to_string()});
            }
        }
        poll(&mut cancel)?;
        Ok(evidence)
    }

    /// Return a fresh, validated quotation for a source jump, never the
    /// previously visible bytes if the grant or selected object has changed.
    pub fn jump(&self,reader:&mut Reader<'_>,cite:&Citation,mut cancel:impl FnMut()->bool)
        -> Result<String> {
        let source=self.resolve(cite.source)?;
        if cite.revision!=source.version ||
            cite.line.checked_sub(1).and_then(|i|source.rows.get(i))!=Some(&cite.row) {
            return Err(Error::BadJump);
        }
        let (_,doc)=read(reader,source.selected,Some(source.version),&mut cancel)?;
        let line=range(cite.row,&doc.bytes)?;
        if line!=cite.text {return Err(Error::Stale);}
        poll(&mut cancel)?;
        Ok(line.to_string())
    }
}
