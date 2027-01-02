//! The standard workspace uses memory. Only admitted, explicit QEMU profiles
//! can claim a pre-provisioned project disk or virtual assistant port.
//! A mounted session never falls back or relinquishes its disk to the shell.
//! Display loss, input loss, and partial transfers clear only the bound
//! plane, reset exclusive input and park the machine.

#[path="desktop_link.rs"]
mod desktop_link;
use desktop_link::Link;
use work_project::Ticket;

use crate::arch::x86_64::apic;
use crate::graphics::{self, FramebufferDescriptor, PixelFormat};
use crate::input;
use desktop_apps::wm::{PixelAllocator, PixelBuf};
use work_owner::{Batch, Device, Notice};
use work_path::{Drain, Format, Mode, Output, Plane};

include!("desktop/pmm_pixels.rs");

fn mode(desc: FramebufferDescriptor) -> Option<Mode> {
    desc.validate().ok()?;
    let format = match desc.format {
        PixelFormat::Bgr => Format::Bgr,
        PixelFormat::Rgb => Format::Rgb,
    };
    Some(Mode {
        width: desc.width,
        height: desc.height,
        stride: desc.stride,
        bytes: desc.size_bytes,
        identity: desc.phys_addr,
        format,
    })
}

struct Owner {
    ticket: Option<Ticket>,
    link: Option<Link>,
    bound: Option<Mode>,
    acquired: bool,
    ready_emitted: bool,
    transferred_pixels: u64,
    partial_transfer: bool,
}

impl Output for Owner {
    fn assistant(&mut self) -> Option<&mut dyn work_runtime::AssistantLink> {
        self.link.as_mut().map(|l| l as &mut dyn work_runtime::AssistantLink)
    }

    fn mode(&self) -> Option<Mode> {
        let current = graphics::descriptor().and_then(mode);
        current.filter(|m| Some(*m) == self.bound)
    }

    fn write(&mut self, expected: Mode, x: usize, y: usize, src: &[u32]) -> usize {
        if Some(expected) != self.bound || src.is_empty() || src.len() > work_shell::W {
            if !src.is_empty() {
                self.partial_transfer = true;
            }
            return 0;
        }
        let wrote = graphics::with_surface(|s| {
            if mode(s.work_descriptor()) != Some(expected) {
                return 0;
            }
            s.blit_rect(src, src.len(), src.len(), 1, x, y)
        })
        .unwrap_or(0);
        if wrote > 0 {
            self.transferred_pixels = self.transferred_pixels.saturating_add(wrote as u64);
        }
        if wrote != src.len() {
            self.partial_transfer = true;
        }
        wrote
    }
}

impl Device for Owner {
    fn project(&mut self) -> Result<Option<work_runtime::Project>,work_path::Reason> {
        let ticket=self.ticket.take().ok_or(work_path::Reason::Loss)?;
        let requested=ticket.mounted();
        let project=crate::project_boot::open(ticket).map_err(|e|{
            crate::kprintln!("[MEOW] PROJECT REFUSED {:?}",e);
            work_path::Reason::Session(work_runtime::Stop::Volume)
        })?;
        if requested!=project.is_some(){ return Err(work_path::Reason::Loss); }
        if let Some(disk)=project.as_ref(){
            crate::kprintln!("[MEOW] PROJECT MOUNTED version={}",disk.version());
        }
        Ok(project)
    }

    fn counters(&mut self) -> Option<work_shell::gauges::Counters> {
        let (total_pages, allocated_pages) = crate::mm::pmm::counters_lockfree();
        Some(work_shell::gauges::Counters {
            cpus: crate::percpu::online_count(),
            total_pages,
            allocated_pages,
            used_bytes: crate::mm::heap::used_bytes(),
            heap_bytes: crate::mm::heap::size_bytes(),
        })
    }

    fn acquire(&mut self) -> bool {
        let ok = input::work_acquire();
        if ok {
            self.acquired = true;
        }
        ok
    }

    fn read(&mut self, buf: &mut Batch) -> Option<(usize, Drain)> {
        input::work_read(buf)
    }

    fn tick(&mut self) -> u64 {
        apic::rdtsc()
    }

    fn wait(&mut self) {
        // The keyboard path is polled. An interrupt-only wait could strand a key.
        for _ in 0..64 {
            core::hint::spin_loop();
        }
    }

    fn notify(&mut self, notice: Notice) {
        match notice {
            Notice::Ready => {
                if self.acquired && self.transferred_pixels > 0 && !self.partial_transfer {
                    self.ready_emitted = true;
                    crate::kprintln!("[MEOW] READY");
                }
            }
            Notice::Repaint(i) => crate::kprintln!("[MEOW] FRAME {}", i),
            Notice::Question(i) => crate::kprintln!("[MEOW] PROMPT {}", i),
            Notice::Armed(i) => crate::kprintln!("[MEOW] QUIET {}", i),
        }
    }

    fn disarm(&mut self) {
        if let Some(link)=&mut self.link { link.close(); }
        input::work_reset();
    }
}

/// Bind and run the unified native MEOW workspace when all prerequisites hold.
///
/// Returns only on safe preflight fallback (before touching input or the
/// framebuffer) or after a verified clean `Ctrl+Q` -> confirm exit with
/// verified display clear and exclusive input reset. Any post-acquisition
/// fault or partial transfer clears safely (only on the bound display),
/// disarms input exclusively, logs `[MEOW] END`, and parks permanently.
#[inline(never)]
pub(crate) fn run(ticket: Ticket) {
    let project=ticket.mounted();
    start(ticket);
    if project {
        crate::kprintln!("[MEOW] PROJECT PARK");
        crate::arch::disable_interrupts();
        loop { crate::arch::halt(); }
    }
}

#[inline(never)]
fn start(ticket: Ticket) {
    if !crate::desktop::session::display_available() {
        crate::kprintln!("[MEOW] REFUSED display owner already active");
        return;
    }

    let Some(desc) = graphics::descriptor() else {
        if let Some(reason) = graphics::fallback_reason() {
            crate::kprintln!(
                "[MEOW] REFUSED display unavailable ({})",
                reason
            );
        } else {
            crate::kprintln!("[MEOW] REFUSED display unavailable (no framebuffer)");
        }
        return;
    };

    let Some(bound) = mode(desc) else {
        crate::kprintln!(
            "[MEOW] REFUSED display invalid ({}x{} stride={} bytes={})",
            desc.width,
            desc.height,
            desc.stride,
            desc.size_bytes
        );
        return;
    };

    if Plane::bind(bound).is_none() {
        crate::kprintln!(
            "[MEOW] REFUSED display unsupported ({}x{} stride={} fmt={})",
            desc.width,
            desc.height,
            desc.stride,
            desc.format.name()
        );
        return;
    }

    if let Err((device, reason)) = input::work_controller_check() {
        crate::kprintln!(
            "[MEOW] REFUSED controller unavailable ({}: {})",
            device,
            reason
        );
        return;
    }

    let hz = apic::tsc_hz();
    if hz == 0 {
        crate::kprintln!("[MEOW] REFUSED tsc unavailable (hz=0)");
        return;
    }

    // All preflight checks succeeded without touching input or display memory.
    // Stop the fallback framebuffer console before acquiring exclusive ownership.
    input::stop_console();

    let mut dev = Owner {
        link: if ticket.assistant() { Link::connect() } else { None },
        ticket: Some(ticket),
        bound: Some(bound),
        acquired: false,
        ready_emitted: false,
        transferred_pixels: 0,
        partial_transfer: false,
    };
    let report = work_owner::run(&mut dev, &PMM_PIXELS, hz);

    let mut cleared = report.cleared;
    let clean_exit = report.outcome.is_ok()
        && cleared
        && dev.ready_emitted
        && !dev.partial_transfer
        && dev.mode() == Some(bound);

    if clean_exit {
        // Confirm the bound surface clears cleanly right before releasing
        // ownership, then perform a final exclusive input reset.
        let final_clear = Plane::bind(bound).is_some_and(|plane| plane.clear(&mut dev))
            && !dev.partial_transfer
            && dev.mode() == Some(bound);
        if final_clear {
            input::work_reset();
            crate::kprintln!(
                "[MEOW] END outcome=Ok(()) cleared=true frames={} delivered={} polls={} refreshes={} peak={} fails={}",
                report.frames,
                report.delivered,
                report.polls,
                report.refreshes,
                crate::mm::heap::peak_used_bytes(),
                crate::mm::heap::alloc_failures(),
            );
            return;
        }
        cleared = false;
    } else if !cleared && dev.mode() == Some(bound) {
        let prev_partial = dev.partial_transfer;
        dev.partial_transfer = false;
        let plane_ok = Plane::bind(bound).is_some_and(|plane| plane.clear(&mut dev));
        let clear_partial = dev.partial_transfer;
        dev.partial_transfer = prev_partial || clear_partial;
        cleared = plane_ok && !clear_partial && dev.mode() == Some(bound);
    }

    // Post-acquisition fault or partial transfer: disarm input exclusively and
    // park permanently so residual input can never type through to a shell.
    input::work_reset();
    crate::kprintln!(
        "[MEOW] END outcome={:?} cleared={} frames={} delivered={} polls={} refreshes={} peak={} fails={} park=true acquired={} ready={} partial={}",
        report.outcome,
        cleared,
        report.frames,
        report.delivered,
        report.polls,
        report.refreshes,
        crate::mm::heap::peak_used_bytes(),
        crate::mm::heap::alloc_failures(),
        dev.acquired,
        dev.ready_emitted,
        dev.partial_transfer,
    );
    crate::arch::disable_interrupts();
    loop {
        crate::arch::halt();
    }
}
