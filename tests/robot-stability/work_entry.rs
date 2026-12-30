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
pub(crate) fn requested()->bool{
    work_path::requested(&mut Selector(IoPort))
}
fn mode(v:FramebufferDescriptor)->Option<Mode>{
    v.validate().ok()?;
    let format=match v.format{PixelFormat::Bgr=>Format::Bgr,PixelFormat::Rgb=>Format::Rgb};
    Some(Mode{width:v.width,height:v.height,stride:v.stride,bytes:v.size_bytes,identity:v.phys_addr,format})
}

struct Owner{bound:Option<Mode>}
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
    fn acquire(&mut self)->bool{input::work_acquire()}
    fn read(&mut self,b:&mut Batch)->Option<(usize,Drain)>{input::work_read(b)}
    fn tick(&mut self)->u64{apic::rdtsc()}
    fn wait(&mut self){
        // The keyboard path is polled. An interrupt-only wait could strand a key.
        for _ in 0..64{core::hint::spin_loop();}
    }
    fn notify(&mut self,n:Notice){
        match n{
            Notice::Ready=>crate::kprintln!("[WORKSPACE] READY v1 volatile=1"),
            Notice::Repaint(i)=>crate::kprintln!("[WORKSPACE] FRAME {}",i),
            Notice::Question(i)=>crate::kprintln!("[WORKSPACE] PROMPT {}",i),
            Notice::Armed(i)=>crate::kprintln!("[WORKSPACE] QUIET {}",i),
        }
    }
    fn disarm(&mut self){input::work_reset();}
}

#[inline(never)]
pub(crate) fn run()->!{
    input::stop_console();
    crate::kprintln!("[WORKSPACE] BEGIN v1 source=opt/meow.workspace");
    let mut dev=Owner{bound:graphics::descriptor().and_then(mode)};
    let hz=apic::tsc_hz();
    let r=work_owner::run(&mut dev,&PMM_PIXELS,hz);
    crate::kprintln!("[WORKSPACE] REFRESHES {}",r.refreshes);
    crate::kprintln!("[WORKSPACE] END outcome={:?} cleared={} frames={} delivered={} polls={} peak={} fails={}",
        r.outcome,r.cleared,r.frames,r.delivered,r.polls,crate::mm::heap::peak_used_bytes(),
        crate::mm::heap::alloc_failures());
    crate::arch::disable_interrupts();
    loop{crate::arch::halt();}
}
