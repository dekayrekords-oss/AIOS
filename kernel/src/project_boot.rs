//! Unified-desktop firmware service admission and durable project bus adapter.
//!
//! Runs before any generic block or filesystem probe so an attempted project or
//! assistant boot never lets generic probes touch storage, and any refusal
//! parks immediately without falling back.
#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicBool, Ordering};

use crate::bootcfg::{BootMode, FwCfgPort, IoPort};
use work_path::Firmware;

static MOUNT_ATTEMPTED: AtomicBool = AtomicBool::new(false);

struct Selector(IoPort);

impl Firmware for Selector {
    fn select(&mut self, selector: u16) {
        self.0.select(selector);
    }

    fn byte(&mut self) -> u8 {
        self.0.read_byte()
    }
}

struct Port;

impl work_project::Bus for Port {
    type Unit = crate::storage::blockdev::BlockPortDevice;

    fn identity(&mut self, device: u32, function: u32) -> u32 {
        crate::arch::x86_64::pci::read_config_u32(0, device, function, 0)
    }

    fn attach_slot(&mut self) -> Option<(Self::Unit, bool)> {
        let slot = crate::storage::virtio_pci::VirtioPciDevice::project_slot()?;
        let port = crate::storage::adapter::BlockPort::attach_on(slot).ok()?;
        let flush = port.flush_available();
        Some((crate::storage::blockdev::BlockPortDevice::new(port), flush))
    }
}

/// Pass 1 of firmware admission; parks permanently on any refusal.
pub(crate) fn inspect() -> work_project::Pending {
    work_project::Pending::inspect(&mut Selector(IoPort)).unwrap_or_else(|e| refuse(e))
}

/// Pass 2 of firmware admission against the resolved boot mode; parks
/// permanently on any refusal. Returns `Some(ticket)` only for an approved
/// desktop boot and `None` only for a selftest boot with no new services.
pub(crate) fn confirm(
    pending: work_project::Pending,
    mode: BootMode,
) -> Option<work_project::Ticket> {
    let desktop = mode == BootMode::Desktop && !mode.runs_the_battery();
    pending
        .confirm(&mut Selector(IoPort), desktop)
        .unwrap_or_else(|e| refuse(e))
}

/// Consume the one-shot desktop ticket and open the authorized durable project
/// volume on PCI `00:05.0`, or return `Ok(None)` without touching storage when
/// no project volume was requested.
pub(crate) fn open(
    ticket: work_project::Ticket,
) -> Result<Option<work_runtime::Project>, work_project::Refusal> {
    if ticket.mounted() && MOUNT_ATTEMPTED.swap(true, Ordering::AcqRel) {
        return Err(work_project::Refusal::Attach);
    }
    ticket.open(&mut Port)
}

fn refuse(reason: work_project::Refusal) -> ! {
    crate::kprintln!("[MEOW] SERVICES REFUSED {:?}", reason);
    crate::arch::disable_interrupts();
    loop {
        crate::arch::halt();
    }
}
