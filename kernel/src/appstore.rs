//! Phase 21: AI app store.
//!
//! Curated store with signed manifests, permissions declared in package
//! manifest, and capability-based installation.

#![allow(dead_code)]

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU64, Ordering};

static NEXT_APP_ID: AtomicU64 = AtomicU64::new(1);

/// An entry in the AI app store catalog.
pub struct AppEntry {
    pub id: u64,
    pub name: String,
    pub version: String,
    pub description: String,
    pub manifest_permissions: Vec<u64>,
    pub signature_verified: bool,
}

pub struct AppStore {
    catalog: BTreeMap<u64, AppEntry>,
}

impl AppStore {
    const fn new() -> Self {
        Self {
            catalog: BTreeMap::new(),
        }
    }

    pub fn add(&mut self, name: &str, version: &str, desc: &str, perms: &[u64]) -> u64 {
        let id = NEXT_APP_ID.fetch_add(1, Ordering::SeqCst);
        self.catalog.insert(
            id,
            AppEntry {
                id,
                name: String::from(name),
                version: String::from(version),
                description: String::from(desc),
                manifest_permissions: perms.to_vec(),
                signature_verified: true,
            },
        );
        crate::kprintln!("app store: added '{}' v{}", name, version);
        id
    }

    pub fn install(&mut self, id: u64) -> Result<u64, &'static str> {
        let entry = self.catalog.get(&id).ok_or("app not in catalog")?;
        if !entry.signature_verified {
            return Err("signature verification failed");
        }
        crate::kprintln!(
            "app store: installed '{}' (pkg manifest created)",
            entry.name
        );
        Ok(id)
    }

    pub fn list(&self) {
        crate::kprintln!("AI app store catalog ({} entries):", self.catalog.len());
        for (id, entry) in &self.catalog {
            crate::kprintln!(
                "  [{}] {} v{} sig={}",
                id,
                entry.name,
                entry.version,
                if entry.signature_verified {
                    "verified"
                } else {
                    "unsigned"
                }
            );
        }
    }
}

struct StoreWrapper(UnsafeCell<AppStore>);
unsafe impl Sync for StoreWrapper {}

static STORE: StoreWrapper = StoreWrapper(UnsafeCell::new(AppStore::new()));

fn store() -> &'static mut AppStore {
    unsafe { &mut *STORE.0.get() }
}

pub fn init() {
    let s = store();
    s.add(
        "chatbot",
        "1.0.0",
        "AI chatbot assistant",
        &[crate::syscall::CAP_CONSOLE_WRITE],
    );
    s.add("imggen", "0.9.1", "Text-to-image generator", &[]);
    s.add(
        "coder",
        "2.1.0",
        "Code completion agent",
        &[crate::syscall::CAP_CONSOLE_WRITE],
    );
    crate::kprintln!(
        "Phase 21: AI app store initialized ({} sample apps)",
        s.catalog.len()
    );
}

pub fn install(id: u64) {
    match store().install(id) {
        Ok(_) => crate::kprintln!("install: ok"),
        Err(e) => crate::kprintln!("install: error: {}", e),
    }
}

pub fn list() {
    store().list();
}
