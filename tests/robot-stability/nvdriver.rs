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

// The existing AIOS GA102 rules are already pinned in the image catalog.
// This path reads a copy of PCI facts. No BAR access, mapping or activation.
#[path = "revision-f/source/kernel/src/gpu/nvidia/identify.rs"]
pub mod ga102;
use core::sync::atomic::{AtomicU8, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum State {
    Unscanned,
    Missing,
    Unsupported,
    LayoutRefused,
    NeedsBackend,
    NeedsFirmware,
}

static BOOT: AtomicU8 = AtomicU8::new(State::Unscanned as u8);

/// One enumeration can include several cards or functions. Retain the most
/// advanced stage reached by any single card. No stage grants ownership.
#[derive(Default)]
pub struct BootScan {
    pub products: Discovery,
    refused_layout: bool,
    vendor_backend: bool,
    valid_layout: bool,
}

fn acceptable(b: ga102::BarLayout) -> bool {
    let ranges = [(b.regs_phys, b.regs_bytes), (b.fb_phys, b.fb_bytes),
                  (b.second_mmio_phys, b.second_mmio_bytes)];
    for (i, &(start, bytes)) in ranges.iter().enumerate() {
        let Some(end) = start.checked_add(bytes) else { return false; };
        if !bytes.is_power_of_two() || start == 0 || start % bytes != 0
            || (i == 0 && end > 1u64 << 32) {
            return false;
        }
        // Earlier ranges have already passed checked_add.
        for &(old, len) in &ranges[..i] {
            if old < end && start < old + len { return false; }
        }
    }
    ga102::fb_map_is_safe(b.regs_bytes) && !ga102::fb_map_is_safe(b.fb_bytes)
}

impl BootScan {
    pub fn probe(&mut self, dev: &ga102::PciFacts, subsystem: Option<u32>) -> (Route, State) {
        let route = self.products.offer(dev.vendor, dev.device, dev.class_base,
                                        dev.class_sub, subsystem);
        let state = match route {
            Route::Other => State::Missing,
            Route::Refused | Route::Unknown => State::Unsupported,
            Route::NeedsVendorBackend(_) => {
                self.vendor_backend = true;
                State::NeedsBackend
            }
            Route::NeedsGsp(_) => {
                if ga102::classify(dev.vendor, dev.device) != ga102::NvidiaKind::Ga102 {
                    State::Unsupported
                } else if ga102::identify(dev).is_ok_and(acceptable) {
                    self.valid_layout = true;
                    State::NeedsFirmware
                } else {
                    self.refused_layout = true;
                    State::LayoutRefused
                }
            }
        };
        (route, state)
    }

    pub fn publish(self) -> State {
        let state = if self.valid_layout { State::NeedsFirmware }
            else if self.refused_layout { State::LayoutRefused }
            else if self.vendor_backend { State::NeedsBackend }
            else if self.products.displays != 0 { State::Unsupported }
            else { State::Missing };
        BOOT.store(state as u8, Ordering::Release);
        state
    }
}

/// A fixed-sized read, independent of the PCI controller and render thread.
pub fn state() -> State {
    match BOOT.load(Ordering::Acquire) {
        1 => State::Missing,
        2 => State::Unsupported,
        3 => State::LayoutRefused,
        4 => State::NeedsBackend,
        5 => State::NeedsFirmware,
        _ => State::Unscanned,
    }
}

/// The last word always identifies the current compute path. A match in
/// the upstream product list must never suggest acceleration to a user.
pub fn status_text(columns: usize) -> Option<&'static str> {
    let detailed = match state() {
        State::Unscanned => "No PCI scan | CPU",
        State::Missing => "NVDriver v0.4.0 | CPU",
        State::Unsupported => "NV unsupported | CPU",
        State::LayoutRefused => "NV BAR refused | CPU",
        State::NeedsBackend => "NV needs vendor | CPU",
        State::NeedsFirmware => "NV needs GSP | CPU",
    };
    [detailed, "NV v0.4.0 | CPU", "CPU"].into_iter().find(|s| s.len() <= columns)
}
