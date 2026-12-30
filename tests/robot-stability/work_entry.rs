//! Dedicated test profile. Completion never opens the shell.
use crate::{arch::x86_64::apic,bootcfg::{FwCfgPort,IoPort},graphics::{self,FramebufferDescriptor,PixelFormat},input};
use desktop_apps::wm::{PixelAllocator,PixelBuf};
use work_owner::{Batch,Device,Notice};
use work_path::{Drain,Firmware,Format,Mode,Output};
include!("desktop/pmm_pixels.rs");

struct Selector(IoPort);
impl Firmware for Selector{
    fn select(&mut self,key:u16){self.0.select(key);}
    fn byte(&mut self)->u8{self.0.read_byte()}
}
pub(crate) fn inspect()->work_station::Pending{
    work_station::Pending::inspect(&mut Selector(IoPort)).unwrap_or_else(|e|refuse(e))
}
pub(crate) fn confirm(p:work_station::Pending,mode:crate::bootcfg::BootMode)->work_station::Ticket{
    let desk=mode==crate::bootcfg::BootMode::Desktop && !mode.runs_the_battery();
    p.confirm(&mut Selector(IoPort),desk,crate::desktop::local_assistant::enabled())
        .unwrap_or_else(|e|refuse(e))
}
fn refuse(e:work_station::Refusal)->!{
    crate::kprintln!("[WORKSPACE] REFUSED {:?}",e);
    crate::arch::disable_interrupts();
    loop{crate::arch::halt();}
}
struct Port;
impl work_station::Bus for Port{
    type Unit=crate::storage::blockdev::BlockPortDevice;
    fn identity(&mut self,d:u32,f:u32)->u32{
        crate::arch::x86_64::pci::read_config_u32(0,d,f,0)
    }
    fn attach_slot(&mut self)->Option<(Self::Unit,bool)>{
        let slot=crate::storage::virtio_pci::VirtioPciDevice::workspace_slot()?;
        let port=crate::storage::adapter::BlockPort::attach_on(slot).ok()?;
        let flush=port.flush_available();
        Some((crate::storage::blockdev::BlockPortDevice::new(port),flush))
    }
}
fn mode(v:FramebufferDescriptor)->Option<Mode>{
    v.validate().ok()?;
    let format=match v.format{PixelFormat::Bgr=>Format::Bgr,PixelFormat::Rgb=>Format::Rgb};
    Some(Mode{width:v.width,height:v.height,stride:v.stride,bytes:v.size_bytes,identity:v.phys_addr,format})
}

struct Owner{bound:Option<Mode>,handle:Option<work_station::Ticket>,durable:bool}
impl Output for Owner{
    fn mode(&self)->Option<Mode>{
        let current=graphics::descriptor().and_then(mode);
        current.filter(|m|Some(*m)==self.bound)
    }
    fn write(&mut self,expected:Mode,x:usize,y:usize,src:&[u32])->usize{
        if Some(expected)!=self.bound || src.is_empty() || src.len()>work_shell::W{return 0;}
        graphics::with_surface(|s|{
            if mode(s.work_descriptor())!=Some(expected){return 0;}
            s.blit_rect(src,src.len(),src.len(),1,x,y)
        }).unwrap_or(0)
    }
}
impl Device for Owner{
    fn counters(&mut self)->Option<work_shell::gauges::Counters>{
        let (total_pages,allocated_pages)=crate::mm::pmm::counters_lockfree();
        Some(work_shell::gauges::Counters{
            cpus:crate::percpu::online_count(),total_pages,allocated_pages,
            used_bytes:crate::mm::heap::used_bytes(),heap_bytes:crate::mm::heap::size_bytes(),
        })
    }
    fn project(&mut self)->Result<Option<work_runtime::Project>,work_path::Reason>{
        let fail=work_path::Reason::Session(work_runtime::Stop::Volume);
        let ticket=self.handle.take().ok_or(fail)?;
        match ticket.open(&mut Port){
            Ok(Some(store)) if self.durable=>{
                crate::kprintln!("[WORKSPACE] PROJECT version={}",store.version());
                Ok(Some(store))
            }
            Ok(None) if !self.durable=>Ok(None),
            Err(e)=>{crate::kprintln!("[WORKSPACE] STORAGE REFUSED {:?}",e);Err(fail)}
            _=>Err(fail),
        }
    }
    fn acquire(&mut self)->bool{input::work_acquire()}
    fn read(&mut self,b:&mut Batch)->Option<(usize,Drain)>{input::work_read(b)}
    fn tick(&mut self)->u64{apic::rdtsc()}
    fn wait(&mut self){
        // The keyboard path is polled. An interrupt-only wait could strand a key.
        for _ in 0..64{core::hint::spin_loop();}
    }
    fn notify(&mut self,n:Notice){
        match n{
            Notice::Ready if self.durable=>crate::kprintln!("[WORKSPACE] READY project-v1 volatile=0"),
            Notice::Ready=>crate::kprintln!("[WORKSPACE] READY v1 volatile=1"),
            Notice::Repaint(i)=>crate::kprintln!("[WORKSPACE] FRAME {}",i),
            Notice::Question(i)=>crate::kprintln!("[WORKSPACE] PROMPT {}",i),
            Notice::Armed(i)=>crate::kprintln!("[WORKSPACE] QUIET {}",i),
        }
    }
    fn disarm(&mut self){input::work_reset();}
}

#[inline(never)]
pub(crate) fn run(ticket:work_station::Ticket)->!{
    input::stop_console();
    let durable=ticket.mounted();
    if durable{crate::kprintln!("[WORKSPACE] BEGIN project-v1 source=opt/meow.workspace");}
    else{crate::kprintln!("[WORKSPACE] BEGIN v1 source=opt/meow.workspace");}
    let mut dev=Owner{handle:Some(ticket),durable,bound:graphics::descriptor().and_then(mode)};
    let hz=apic::tsc_hz();
    let r=work_owner::run(&mut dev,&PMM_PIXELS,hz);
    crate::kprintln!("[WORKSPACE] REFRESHES {}",r.refreshes);
    crate::kprintln!("[WORKSPACE] END outcome={:?} cleared={} frames={} delivered={} polls={} peak={} fails={}",
        r.outcome,r.cleared,r.frames,r.delivered,r.polls,crate::mm::heap::peak_used_bytes(),
        crate::mm::heap::alloc_failures());
    crate::arch::disable_interrupts();
    loop{crate::arch::halt();}
}
