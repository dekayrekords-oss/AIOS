//! Pure PCI bus traversal decisions (no allocation, no device access).
//!
//! `pci.rs` supplies config-space reads through [`BusAccess`]; this module
//! decides which functions to probe, when to descend a bridge secondary bus,
//! and which buses have already been scanned. Keeping the decisions here lets
//! host tests exercise real traversal rules without PCI hardware.

pub const MAX_BUS_DEPTH: u32 = 12;

/// A 256-bit visited-bus set.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BusSeen {
    bits: [u64; 4],
}

impl BusSeen {
    pub const fn new() -> Self {
        Self { bits: [0; 4] }
    }

    /// Mark `bus` visited. Returns `true` if it was not already visited.
    #[inline]
    pub fn insert(&mut self, bus: u8) -> bool {
        let idx = (bus / 64) as usize;
        let bit = (bus % 64) as u64;
        let was = (self.bits[idx] & (1u64 << bit)) != 0;
        self.bits[idx] |= 1u64 << bit;
        !was
    }
}

/// Minimal device facts the traversal needs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FnInfo {
    /// PCI multifunction bit (header register bit 7) as reported on function 0.
    pub multifunction: bool,
    /// Secondary bus number for a PCI-to-PCI bridge, else `None`.
    pub secondary_bus: Option<u8>,
}

impl FnInfo {
    pub const fn bridge_secondary(&self) -> Option<u8> {
        self.secondary_bus
    }
}

/// Config-space/device access needed by the traversal.
pub trait BusAccess {
    /// Read a function. Returns `None` when no function is present.
    fn read(&mut self, bus: u8, dev: u8, func: u8) -> Option<FnInfo>;
    /// Visit a present function.
    fn visit(&mut self, bus: u8, dev: u8, func: u8, info: FnInfo);
}

/// Scan `bus` recursively: probe function 0, probe functions 1-7 only when
/// function 0 reports the multifunction bit, visit every present function, and
/// descend the secondary bus of every bridge function (including non-zero
/// function numbers). Each bus is scanned at most once.
pub fn scan_bus<A: BusAccess>(access: &mut A, bus: u8, depth: u32, seen: &mut BusSeen) {
    if depth > MAX_BUS_DEPTH {
        return;
    }
    // The first path marks a bus seen even when it reaches the depth limit.
    if !seen.insert(bus) {
        return;
    }
    for dev in 0..32u8 {
        let Some(func0) = access.read(bus, dev, 0) else {
            continue;
        };
        access.visit(bus, dev, 0, func0);
        let mut bridges: [Option<u8>; 8] = [None; 8];
        bridges[0] = func0.bridge_secondary();

        if func0.multifunction {
            for func in 1..8u8 {
                if let Some(info) = access.read(bus, dev, func) {
                    bridges[func as usize] = info.bridge_secondary();
                    access.visit(bus, dev, func, info);
                }
            }
        }

        for secondary in bridges.into_iter().flatten() {
            scan_bus(access, secondary, depth + 1, seen);
        }
    }
}

/// Scan the PCI hierarchy starting at bus 0.
pub fn scan_hierarchy<A: BusAccess>(access: &mut A) {
    let mut seen = BusSeen::new();
    scan_bus(access, 0, 0, &mut seen);
}
