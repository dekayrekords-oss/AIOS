#![no_std]
#![forbid(unsafe_code)]
//! AIOS NVIDIA provider. The PCI walk offers already discovered functions.
//! Admission precedes hardware ownership. A possible match cannot make a live
//! card, select a firmware ABI, switch the framebuffer or accept compute work.
use nv_rs_core::{hardware, inventory, profile};

pub const ID: &str = "NVDriver v0.4.0";
pub const COMMIT: &str = "84225abe7d4097cf51fb43c7fbe33441f9d38603";
pub const FALLBACK: &str = "framebuffer+cpu";

#[derive(Debug, PartialEq, Eq)]
pub enum Route {
    Other,
    Refused,
    Unknown,
    NeedsVendorBackend(&'static str),
    NeedsGsp(&'static str),
}

#[derive(Default)]
pub struct Discovery {
    pub displays: u32,
    pub candidates: u32,
}

pub fn preferred_abi() -> Option<&'static str> {
    profile::newest_first().next().map(|i| profile::PROFILES[i].version)
}

/// Only type-zero PCI display or 3D functions carry this subsystem pair.
/// No extra config-space access for unrelated PCI devices.
pub fn needs_subsystem(vendor: u16, class: u8, subclass: u8) -> bool {
    vendor == 0x10de && class == 3 && matches!(subclass, 0 | 2)
}

impl Discovery {
    pub fn offer(&mut self, vendor: u16, device: u16, class: u8, subclass: u8,
                 subsystem: Option<u32>) -> Route {
        if !needs_subsystem(vendor, class, subclass) {
            return Route::Other;
        }
        self.displays = self.displays.saturating_add(1);
        let Some(value) = subsystem.filter(|v| *v != u32::MAX) else {
            return Route::Refused;
        };
        let (sv, sd) = (value as u16, (value >> 16) as u16);
        if device == 0xffff || !hardware::pci_admitted(class, u32::from(subclass),
                                                       vendor, device, sv, sd) {
            return Route::Refused;
        }
        let Some(p) = hardware::product(device, sv, sd) else {
            return Route::Unknown;
        };
        // The generic lookup can also return experimental board overrides.
        // Limit this default to upstream's stock, subsystem-matched products.
        if !hardware::PRODUCTS.iter().any(|q| q.device == p.device &&
            q.subvendor == p.subvendor && q.subdevice == p.subdevice &&
            q.route == p.route && q.name == p.name) {
            return Route::Refused;
        }
        match p.route {
            hardware::Route::Proprietary => Route::NeedsVendorBackend(p.name),
            hardware::Route::BothGsp | hardware::Route::OpenOnly => {
                self.candidates = self.candidates.saturating_add(1);
                Route::NeedsGsp(p.name)
            }
        }
    }
}

/// Route the registered-card query through NVDriver. No owned GPU exists
/// until an AIOS resource/firmware adapter has taken and verified ownership.
pub fn card_info(out: &mut [u8]) -> i32 {
    inventory::card_info(out, &inventory::EmptyInventory)
}

pub fn inventory_clean() -> bool {
    let mut card = [0xa5; 72];
    card_info(&mut card) == 0 && card == [0; 72] && profile::active().is_none()
}
