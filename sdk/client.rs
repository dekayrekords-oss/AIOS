//! MEOW OS application wire format v1. One input, one reply.
#![no_std]
pub const HEADER:usize=32;
pub const LIMIT:usize=3584;
pub type Packet=[u8;HEADER];
pub const OPEN:u8=1;
pub const KEY:u8=2;
pub const POINT:u8=3;
pub const SELECTED:u8=4;
pub const CANCEL:u8=5;
pub const LOST:u8=6;
pub const FILL:u8=16;
pub const CHOOSE:u8=17;
pub const WAIT:u8=18;
pub const EXIT:u8=19;

#[derive(Debug,PartialEq,Eq)]
pub enum Error{Size,Version,Value}

pub struct Message<'a>(&'a[u8]);
impl<'a> Message<'a>{
    pub fn read(p:&'a[u8])->Result<Self,Error>{
        if !(HEADER..=HEADER+LIMIT).contains(&p.len()) || word(p,4)as usize!=p.len(){return Err(Error::Size);}
        if p[..2]!=[1,0]{return Err(Error::Version);}
        if p[3]!=0 || p[8..16]==[0;8] || p[16..24]==[0;8]{return Err(Error::Value);}
        let m=Self(p);
        let (a,b)=(m.a(),m.b());
        let ok=match m.kind(){
            OPEN=>a>0 && b>0, KEY=>a<=65535 && b<=255, POINT=>b<=255,
            SELECTED|CANCEL|LOST|CHOOSE|WAIT|EXIT=>a==0 && b==0,
            FILL=>a<=0x00ff_ffff && b==0,
            _=>false,
        };
        if !ok || m.kind()!=SELECTED && p.len()!=HEADER{return Err(Error::Value);}
        Ok(m)
    }
    pub fn kind(&self)->u8{self.0[2]}
    pub fn body(&self)->&[u8]{&self.0[HEADER..]}
    pub fn a(&self)->u32{word(self.0,24)}
    pub fn b(&self)->u32{word(self.0,28)}
    pub fn answer(&self,kind:u8,value:u32)->Packet{
        let mut out=[0;HEADER];
        out[0]=1;out[2]=kind;out[4]=HEADER as u8;
        out[8..24].copy_from_slice(&self.0[8..24]);
        out[24..28].copy_from_slice(&value.to_le_bytes());
        out
    }
}
fn word(p:&[u8],i:usize)->u32{u32::from_le_bytes(p[i..i+4].try_into().unwrap())}
