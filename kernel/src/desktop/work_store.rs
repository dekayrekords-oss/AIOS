//! A provisioned disposable project volume with two independent selectors.
//! No device discovery, unsafe code, partition scan or implicit formatting.
//! The caller exclusively owns the BlockDevice across observation and commit.
#![no_std]
extern crate alloc;
use alloc::{vec,vec::Vec};
use aios_storage_block::BlockDevice;
use vault::{Vault,Image,DRAFT};

const SZ:usize=512;
const ONE:usize=19*SZ;
const PAGES:usize=(DRAFT+1)*19;
pub const SECTORS:u64=(PAGES*2+4) as u64;
type Page=[u8;SZ];

#[derive(Copy,Clone,Debug,Eq,PartialEq)]
pub enum Fault{Identity,Geometry,ReadOnly,Io,Ambiguous,Corrupt,Changed,Exhausted,Retired}
type Answer<T>=Result<T,Fault>;
#[derive(Clone,Copy,Eq,PartialEq,Debug)]
pub struct Owner{volume:[u8;16],user:u64}
impl Owner{
    pub fn new(volume:[u8;16],user:u64)->Answer<Self>{
        if volume==[0;16]||user==0{return Err(Fault::Identity);}
        Ok(Self{volume,user})
    }
    pub fn user(&self)->u64{self.user}
}

// IEEE CRC for accidental damage only. Neither the identity label nor this
// checksum authenticates media. No data on these volumes may be trusted.
const fn table()->[u32;256]{
    let mut out=[0;256];
    let mut n=0;
    while n<256{
        let mut v=n as u32;let mut i=0;
        while i<8{v=if v&1!=0{(v>>1)^0xedb8_8320}else{v>>1};i+=1;}
        out[n]=v;n+=1;
    }
    out
}
const TABLE:[u32;256]=table();
fn crc(bytes:&[u8])->u32{
    let mut v=u32::MAX;
    for &b in bytes{v=(v>>8)^TABLE[((v as u8)^b)as usize];}
    !v
}
fn page(owner:Owner,sequence:u64,sum:u32)->Page{
    let mut p=[0;SZ];
    p[..8].copy_from_slice(if sequence==0{b"MEOWVOL1"}else{b"MEOWSEL1"});
    p[8..24].copy_from_slice(&owner.volume);
    p[24..32].copy_from_slice(&owner.user.to_le_bytes());
    p[32..40].copy_from_slice(&SECTORS.to_le_bytes());
    p[40..48].copy_from_slice(&sequence.to_le_bytes());
    p[48..52].copy_from_slice(&sum.to_le_bytes());
    let mark=crc(&p[..508]);
    p[508..].copy_from_slice(&mark.to_le_bytes());
    p
}

#[derive(Clone,Copy,Debug,Eq,PartialEq)]
struct Record{seq:u64,sum:u32}
impl Record{
    fn parse(owner:Owner,p:&Page)->Answer<Option<Self>>{
        if p[508..]!=crc(&p[..508]).to_le_bytes(){return Ok(None);}
        let seq=u64::from_le_bytes(p[40..48].try_into().unwrap());
        let sum=u32::from_le_bytes(p[48..52].try_into().unwrap());
        if seq==0||page(owner,seq,sum)!=*p{return Err(Fault::Identity);}
        Ok(Some(Self{seq,sum}))
    }
    fn first(self)->u64{3+((self.seq-1)%2)*(PAGES as u64)}
    fn encode(self,owner:Owner)->Page{page(owner,self.seq,self.sum)}
}

fn validate(owner:Owner,image:&Image)->Answer<Vec<u8>>{
    if image.len()!=DRAFT+1||image.iter().any(|p|p.len()!=ONE||p[ONE-SZ..].iter().any(|&b|b!=0x63)){
        return Err(Fault::Corrupt);
    }
    Vault::mount(owner.user,image).map_err(|_|Fault::Corrupt)?;
    Ok(image.concat())
}

/// Create new bytes only. Deliberately no API for formatting an actual device.
pub fn fixture(owner:Owner,image:&Image)->Answer<Vec<u8>>{
    let payload=validate(owner,image)?;
    let mut v=vec![0;SECTORS as usize*SZ];
    let label=page(owner,0,0);
    let end=v.len()-SZ;
    v[..SZ].copy_from_slice(&label);
    v[end..].copy_from_slice(&label);
    let current=page(owner,1,crc(&payload));
    v[SZ..2*SZ].copy_from_slice(&current);
    v[2*SZ..3*SZ].copy_from_slice(&current);
    v[3*SZ..3*SZ+payload.len()].copy_from_slice(&payload);
    Ok(v)
}
fn layout(dev:&impl BlockDevice)->Answer<()>{
    let g=dev.info();
    if g.sector_size!=SZ as u32||g.sector_count!=SECTORS{return Err(Fault::Geometry);}
    Ok(())
}
fn read(dev:&mut impl BlockDevice,lba:u64)->Answer<Page>{
    let mut p=[0;SZ];
    dev.read_sector(lba,&mut p).map_err(|_|Fault::Io)?;
    Ok(p)
}
fn tags(dev:&mut impl BlockDevice,owner:Owner)->Answer<(Record,Option<u64>)>{
    layout(dev)?;
    let p=page(owner,0,0);
    if read(dev,0)?!=p||read(dev,SECTORS-1)?!=p{return Err(Fault::Identity);}
    let a=Record::parse(owner,&read(dev,1)?)?;
    let b=Record::parse(owner,&read(dev,2)?)?;
    match (a,b){
        (Some(x),Some(y)) if x==y=>Ok((x,None)),
        (Some(x),Some(y)) if x.seq.checked_add(1)==Some(y.seq)=>Ok((y,Some(1))),
        (Some(x),Some(y)) if y.seq.checked_add(1)==Some(x.seq)=>Ok((x,Some(2))),
        (None,Some(y))=>Ok((y,Some(1))),
        (Some(x),None)=>Ok((x,Some(2))),
        _=>Err(Fault::Corrupt),
    }
}
fn content(dev:&mut impl BlockDevice,r:Record)->Answer<Vec<u8>>{
    let mut payload=vec![0;PAGES*SZ];
    dev.read(r.first(),&mut payload).map_err(|_|Fault::Io)?;
    if crc(&payload)!=r.sum{return Err(Fault::Corrupt);}
    Ok(payload)
}
fn unpack(payload:&[u8])->Image{
    payload.chunks_exact(ONE).map(<[u8]>::to_vec).collect()
}
fn publish(dev:&mut impl BlockDevice,lba:u64,p:&Page)->Answer<()>{
    dev.write_sector(lba,p).map_err(|_|Fault::Ambiguous)?;
    dev.flush().map_err(|_|Fault::Ambiguous)?;
    if read(dev,lba).map_err(|_|Fault::Ambiguous)?!=*p{return Err(Fault::Ambiguous);}
    Ok(())
}

/// Store has no bare write, access to the backing device or reset operation.
/// Take the medium back by consuming the complete session, including on error.
pub struct Store<D:BlockDevice>{
    medium:D,
    owner:Owner,
    current:Record,
    payload:Vec<u8>,
    retired:bool,
}

impl<D:BlockDevice> Store<D>{
    pub fn open(mut medium:D,owner:Owner)->Answer<Self>{
        let state=tags(&mut medium,owner)?;
        let payload=content(&mut medium,state.0)?;
        validate(owner,&unpack(&payload))?;
        if tags(&mut medium,owner)?!=state{return Err(Fault::Changed);}
        Ok(Self{medium,owner,current:state.0,payload,retired:false})
    }
    pub fn finish(self)->D{self.medium}
    pub fn version(&self)->u64{self.current.seq}
    pub fn user(&self)->u64{self.owner.user}
    pub fn image(&self)->Answer<Image>{
        if self.retired{return Err(Fault::Retired);}
        Ok(unpack(&self.payload))
    }
    pub fn writable(&self)->bool{!self.retired&&!self.medium.read_only()}
    pub fn commit(&mut self,seen:u64,image:&Image)->Answer<u64>{
        if self.retired{return Err(Fault::Retired);}
        if seen!=self.version(){return Err(Fault::Changed);}
        if !self.writable(){return Err(Fault::ReadOnly);}
        let payload=validate(self.owner,image)?;
        self.retired=true;
        let n=self.replace(payload)?;
        self.retired=false;
        Ok(n)
    }
    fn replace(&mut self,payload:Vec<u8>)->Answer<u64>{
        let d=&mut self.medium;
        let (base,repair)=tags(d,self.owner)?;
        if base!=self.current||content(d,base)?!=self.payload{return Err(Fault::Changed);}
        if self.payload==payload{return Ok(base.seq);}
        let seq=base.seq.checked_add(1).ok_or(Fault::Exhausted)?;
        // Probe flush support before the first write. No write-back flag or
        // cache read substitutes for a completed device barrier.
        d.flush().map_err(|_|Fault::Io)?;
        if tags(d,self.owner)?!=(base,repair)||content(d,base)?!=self.payload{
            return Err(Fault::Changed);
        }
        if let Some(lba)=repair{
            publish(d,lba,&base.encode(self.owner))?;
        }
        if tags(d,self.owner)?!=(base,None){return Err(Fault::Changed);}
        // Do not disturb either selector until the complete other bank is stable.
        let next=Record{seq,sum:crc(&payload)};
        d.write(next.first(),&payload).map_err(|_|Fault::Io)?;
        d.flush().map_err(|_|Fault::Io)?;
        if content(d,next)?!=payload||tags(d,self.owner)?!=(base,None)||content(d,base)?!=self.payload{
            return Err(Fault::Changed);
        }
        let header=next.encode(self.owner);
        publish(d,1,&header)?;
        if tags(d,self.owner).map_err(|_|Fault::Ambiguous)?!=(next,Some(2)){
            return Err(Fault::Ambiguous);
        }
        publish(d,2,&header)?;
        if tags(d,self.owner).map_err(|_|Fault::Ambiguous)?!=(next,None)||
           content(d,next).map_err(|_|Fault::Ambiguous)?!=payload||
           content(d,base).map_err(|_|Fault::Ambiguous)?!=self.payload{
            return Err(Fault::Ambiguous);
        }
        self.payload=payload;
        self.current=next;
        Ok(seq)
    }
}
