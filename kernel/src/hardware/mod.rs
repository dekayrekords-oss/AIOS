//! Hardware subsystem: device discovery and manifest generation.
//!
//! Phase 2 deliverable. PCI enumeration is the first structured hardware
//! discovery pass; later phases add USB descriptors, ACPI/SMBIOS, and
//! device-tree parsing, all feeding the same structured manifest.

pub mod pci;
pub mod pci_config;
pub mod pci_scan;
