//! Phase 12: package manager (kernel-side registry).
//!
//! Tracks installed packages and their capability entitlements. The
//! package format is a manifest + embedded program bundle. The kernel
//! maintains a registry at boot listing all bundled programs. Full
//! install/remove/upgrade over the network requires Phase 15 (persistent
//! storage) and Phase 23 (fleet management).

#![allow(dead_code)]

use core::sync::atomic::{AtomicU64, Ordering};

static NEXT_PKG_ID: AtomicU64 = AtomicU64::new(1);

/// Package manifest — metadata for an installed package.
#[derive(Debug, Clone)]
pub struct PackageManifest {
    pub name: &'static str,
    pub version: &'static str,
    pub description: &'static str,
    pub entry_point: &'static str,
    pub permissions: &'static [u64],
}

/// An installed package with its manifest and package ID.
pub struct InstalledPackage {
    pub id: u64,
    pub manifest: PackageManifest,
}

/// Package registry — tracks installed packages.
pub struct PackageManager {
    count: usize,
}

impl PackageManager {
    pub const fn new() -> Self {
        Self { count: 0 }
    }

    pub fn count(&self) -> usize {
        self.count
    }

    pub fn next_id() -> u64 {
        NEXT_PKG_ID.fetch_add(1, Ordering::SeqCst)
    }

    pub fn register(&mut self) -> u64 {
        let id = Self::next_id();
        self.count += 1;
        id
    }
}

use core::cell::UnsafeCell;

struct PkgMgrWrapper(UnsafeCell<PackageManager>);

unsafe impl Sync for PkgMgrWrapper {}

static PKGMGR: PkgMgrWrapper = PkgMgrWrapper(UnsafeCell::new(PackageManager::new()));

fn pkgmgr() -> &'static mut PackageManager {
    unsafe { &mut *PKGMGR.0.get() }
}

/// Register all bundled packages at boot. Returns the count.
pub fn init() {
    let pm = pkgmgr();
    // Register embedded programs as packages.
    let programs = crate::embedded::PROGRAMS;
    for prog in programs {
        let manifest = PackageManifest {
            name: prog.0,
            version: "1.0.0",
            description: "embedded program",
            entry_point: prog.0,
            permissions: &[],
        };
        let id = pm.register();
        let _ = (id, manifest);
    }
    crate::kprintln!(
        "Phase 12: package manager initialized ({} bundled package(s))",
        pm.count()
    );
}

/// List installed packages to the serial console.
pub fn list_packages() {
    let pm = pkgmgr();
    crate::kprintln!("packages ({}):", pm.count());
    let programs = crate::embedded::PROGRAMS;
    for prog in programs {
        crate::kprintln!("  {} v1.0.0  [entry: {}]", prog.0, prog.0);
    }
}
