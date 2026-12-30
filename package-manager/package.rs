//! Single-object lab packages. All integers little endian.
//! v1: magic[8], kind=1, name_len:u8, SDK:u16, schema:u32, version:u64,
//! rights:u32, size:u16, build-source SHA-256, payload SHA-256, ASCII id,
//! payload, Ed25519 signature over all previous bytes. No paths or hooks.
//! A trusted external catalog supplies package identity, signer, expected
//! source digest and maximum rights. A package cannot select a key.
#![no_std]
extern crate alloc;
#[cfg(test)]
extern crate std;
use alloc::{vec::Vec,string::String};
#[path="provider.rs"]
mod provider;
pub use provider::digest;
#[cfg(meow_store)]
#[path="install_store.rs"]
pub mod store;
#[cfg(all(meow_store,meow_openssl,test))]
#[path="package_checks.rs"]
mod checks;

pub type Hash=[u8;32];
pub const UI:u32=1;
pub const EVENTS:u32=2;
pub const READ_SELECTED:u32=4;
pub const SAVE_SELECTED:u32=8;
pub const ALL:u32=UI|EVENTS|READ_SELECTED|SAVE_SELECTED;
pub const SDK:u16=1;
const HEADER:usize=94;
pub const MAX_PAYLOAD:usize=2048;
pub const MAX_NAME:usize=64;
pub const MAX_BUNDLE:usize=HEADER+MAX_PAYLOAD+MAX_NAME+64;
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum Error{
    Format,Owner,Origin,Signature,Integrity,Unavailable,Unsupported,
    Rollback,Permission,Missing,Stale,Full,Staged,Recovery,Migration,
}
pub type Result<T>=core::result::Result<T,Error>;

#[derive(Clone)]
pub struct Authority{
    name:String,key:Hash,cap:u32,
}

fn name_ok(name:&str)->bool{
    !name.is_empty() && name.len()<=MAX_NAME && name.contains('.') &&
    name.split('.').all(|p| p.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && p.bytes().all(|b|b.is_ascii_lowercase() || b.is_ascii_digit()))
}

impl Authority{
    /// Construct only at the trusted issuer boundary, outside the package.
    pub fn provision(app:&str,publisher:Hash,maximum:u32)->Result<Self>{
        if !name_ok(app) || publisher==[0;32] || maximum & !ALL!=0{return Err(Error::Format);}
        Ok(Self{name:app.into(),key:publisher,cap:maximum})
    }
    pub fn verify<'a>(&self,blob:&'a [u8],source:Hash)->Result<Checked<'a>>{
        if blob.len()<HEADER+64 || blob.len()>MAX_BUNDLE {return Err(Error::Format);}
        let (signed,signature)=blob.split_at(blob.len()-64);
        if &signed[..8]!=b"MEOWPK01" || signed[8]!=1 {return Err(Error::Format);}
        let mut r=Cursor(&signed[9..]);
        let n=r.byte()? as usize;
        let sdk=u16::from_le_bytes(r.array()?);
        let schema=u32::from_le_bytes(r.array()?);
        let version=u64::from_le_bytes(r.array()?);
        let rights=u32::from_le_bytes(r.array()?);
        let len=u16::from_le_bytes(r.array()?) as usize;
        let origin:Hash=r.array()?;
        let sha:Hash=r.array()?;
        if !(1..=MAX_NAME).contains(&n) || !(1..=MAX_PAYLOAD).contains(&len)
            || version==0 || r.0.len()!=n+len {return Err(Error::Format);}
        let name=core::str::from_utf8(r.bytes(n)?).map_err(|_|Error::Format)?;
        let data=r.bytes(len)?;
        if !name_ok(name) || !r.0.is_empty(){return Err(Error::Format);}
        provider::verify(&self.key,signature.try_into().map_err(|_|Error::Format)?,signed)?;
        if name!=self.name || origin==[0;32] || origin!=source {return Err(Error::Origin);}
        if sdk!=SDK || !matches!(schema,1|2){return Err(Error::Unsupported);}
        if rights & !self.cap!=0 || rights&UI==0 || rights&EVENTS==0{return Err(Error::Permission);}
        if digest(data)?!=sha{return Err(Error::Integrity);}
        Ok(Checked{summary:Summary{name:name.into(),sdk,schema,version,rights,
            source:origin,payload:sha,publisher:digest(&self.key)?,bundle:digest(blob)?,bytes:len},data})
    }
}

#[derive(Debug,Clone,PartialEq,Eq)]
pub struct Summary{
    pub name:String,pub sdk:u16,pub schema:u32,pub version:u64,pub rights:u32,
    pub source:Hash,pub payload:Hash,pub publisher:Hash,pub bundle:Hash,pub bytes:usize,
}
#[derive(Debug)]
pub struct Checked<'a>{summary:Summary,data:&'a[u8]}
impl<'a> Checked<'a>{
    pub fn summary(&self)->&Summary{&self.summary}
    pub fn contents(&self)->&'a[u8]{self.data}
}

struct Cursor<'a>(&'a[u8]);
impl<'a> Cursor<'a>{
    fn bytes(&mut self,n:usize)->Result<&'a[u8]>{
        if n>self.0.len(){return Err(Error::Format);}
        let (v,rest)=self.0.split_at(n);
        self.0=rest;
        Ok(v)
    }
    fn array<const N:usize>(&mut self)->Result<[u8;N]>{
        self.bytes(N)?.try_into().map_err(|_|Error::Format)
    }
    fn byte(&mut self)->Result<u8>{Ok(self.bytes(1)?[0])}
}

/// Produce canonical signing input from an opaque regular payload. Signing
/// authority lives elsewhere. The verification path does not use this encoder.
pub fn canonical(name:&str,version:u64,schema:u32,rights:u32,source:Hash,data:&[u8])->Result<Vec<u8>>{
    if !name_ok(name) || version==0 || !(1..=2).contains(&schema) ||
       rights & !ALL!=0 || rights&(UI|EVENTS)!=(UI|EVENTS) ||
       source==[0;32] || data.is_empty() || data.len()>MAX_PAYLOAD{return Err(Error::Format);}
    let mut v=Vec::with_capacity(HEADER+name.len()+data.len());
    v.extend_from_slice(b"MEOWPK01");
    v.extend_from_slice(&[1,name.len()as u8]);
    v.extend_from_slice(&SDK.to_le_bytes());
    v.extend_from_slice(&schema.to_le_bytes());
    v.extend_from_slice(&version.to_le_bytes());
    v.extend_from_slice(&rights.to_le_bytes());
    v.extend_from_slice(&(data.len()as u16).to_le_bytes());
    v.extend_from_slice(&source);
    v.extend_from_slice(&digest(data)?);
    v.extend_from_slice(name.as_bytes());
    v.extend_from_slice(data);
    Ok(v)
}

#[cfg(all(test,not(meow_openssl)))]
#[test]
fn unlinked_provider_cannot_admit(){
    let a=Authority::provision("lab.test",[1;32],ALL).unwrap();
    let mut msg=[1u8;HEADER+64+9];
    msg[..8].copy_from_slice(b"MEOWPK01");
    msg[9]=8;
    msg[28..30].copy_from_slice(&1u16.to_le_bytes());
    msg[HEADER..HEADER+8].copy_from_slice(b"lab.test");
    assert_eq!(a.verify(&msg,[2;32]).unwrap_err(),Error::Unavailable);
    assert_eq!(digest(b"test"),Err(Error::Unavailable));
}
