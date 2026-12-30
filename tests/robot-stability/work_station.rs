//! Single-boot project profile for a separate, isolated workspace image.
//! Never call the generic probe or use fallback storage on its behalf.
#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;
use alloc::boxed::Box;
use aios_storage_block::{BlockDevice,BoxBlockDevice,BlockInfo,BlockError,SyncError};
use work_path::{Firmware,Profile,profile};
use work_runtime::Project;
use work_store::{Owner,Store,SECTORS};

pub const SLOT:u32=5;
const MODERN:u32=0x1042_1af4;
const OLD:u32=0x1001_1af4;
const ACCOUNT:u64=7;

#[derive(Debug,Clone,Copy,Eq,PartialEq)]
pub enum Refusal{Firmware,Mode,Changed,Inventory,Attach,Features,Volume}

/// Read bus zero identification dwords only until attach. The trusted adapter
/// must enforce the same fixed function and modern device ID at attach time.
pub trait Bus{
    type Unit:BlockDevice+'static;
    fn identity(&mut self,device:u32,function:u32)->u32;
    fn attach_slot(&mut self)->Option<(Self::Unit,bool)>;
}
pub struct Pending(Profile);
pub struct Ticket(Profile);
impl Pending{
    pub fn inspect(f:&mut impl Firmware)->Result<Self,Refusal>{
        profile(f).map(Self).ok_or(Refusal::Firmware)
    }
    pub fn confirm(self,f:&mut impl Firmware,desktop:bool,assistant:bool)->Result<Ticket,Refusal>{
        if !desktop || assistant{return Err(Refusal::Mode);}
        if profile(f)!=Some(self.0){return Err(Refusal::Changed);}
        Ok(Ticket(self.0))
    }
}
fn check(bus:&mut impl Bus)->Result<(),Refusal>{
    for dev in 0..32{
        for fun in 0..8{
            let v=bus.identity(dev,fun);
            let selected=dev==SLOT && fun==0;
            if (selected && v!=MODERN) || (!selected && matches!(v,MODERN|OLD)){
                return Err(Refusal::Inventory);
            }
        }
    }
    Ok(())
}

/// Keep exactly one successfully attached port until CPU park, even on
/// an error. No DMA buffer reuse on an uncertain completion or reset.
/// This policy is for a non-returning boot path and a sole exclusive disk.
struct Reserved<T:BlockDevice+'static>(&'static mut T);
impl<T:BlockDevice+'static> BlockDevice for Reserved<T>{
    fn info(&self)->BlockInfo{self.0.info()}
    fn read_only(&self)->bool{self.0.read_only()}
    fn flush(&mut self)->Result<(),SyncError>{self.0.flush()}
    fn read_sector(&mut self,j:u64,b:&mut[u8])->Result<(),BlockError>{self.0.read_sector(j,b)}
    fn write_sector(&mut self,j:u64,b:&[u8])->Result<(),BlockError>{self.0.write_sector(j,b)}
    fn read(&mut self,j:u64,b:&mut[u8])->Result<(),BlockError>{self.0.read(j,b)}
    fn write(&mut self,j:u64,b:&[u8])->Result<(),BlockError>{self.0.write(j,b)}
}
impl Ticket{
    pub fn mounted(&self)->bool{matches!(self.0,Profile::Project(_))}
    pub fn open(self,bus:&mut impl Bus)->Result<Option<Project>,Refusal>{
        let Profile::Project(id)=self.0 else{return Ok(None)};
        let owner=Owner::new(id,ACCOUNT).map_err(|_|Refusal::Volume)?;
        check(bus)?;
        check(bus)?;
        let (unit,flush)=bus.attach_slot().ok_or(Refusal::Attach)?;
        let device=Reserved(Box::leak(Box::new(unit)));
        let info=device.info();
        if !flush || device.read_only() || info.sector_count!=SECTORS || info.sector_size!=512{
            return Err(Refusal::Features);
        }
        check(bus)?;
        let boxed:BoxBlockDevice=Box::new(device);
        let store=Store::open(boxed,owner).map_err(|_|Refusal::Volume)?;
        if !store.writable(){return Err(Refusal::Features);}
        check(bus)?;
        Ok(Some(store))
    }
}
