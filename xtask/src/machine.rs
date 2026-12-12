//! Machine profile loading from TOML.

use crate::build::project_root;
use serde::Deserialize;

/// Which boot a machine profile asks the guest for.
///
/// The default is the boot every profile has always had: the self-test
/// battery, then the desktop session. `desktop` skips the battery, which is
/// what a person sitting in front of the screen wants; the guest checks still
/// run the battery first, so their markers are unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BootMode {
    /// The self-test battery, then the desktop session.
    #[default]
    Selftest,
    /// No battery: the desktop session starts right after init.
    Desktop,
}

/// Machine configuration profile.
#[derive(Debug, Clone, Deserialize)]
pub struct MachineProfile {
    #[allow(dead_code)]
    pub name: String,
    pub memory_mb: u32,
    pub cpus: u32,
    #[serde(default = "default_machine")]
    pub machine: String,
    #[serde(default)]
    pub display: Option<String>,
    #[serde(default)]
    pub devices: DeviceConfig,
    /// Which boot this profile asks for. Absent means the battery, so every
    /// profile that does not name it is unchanged.
    #[serde(default)]
    pub boot: BootMode,
    /// How many tests the suite run on this profile is expected to contain.
    ///
    /// Optional, and only ever a *budget* input (see `crate::timeout`): it
    /// sizes the derived wall-clock budget. A run that contains more or fewer
    /// tests than declared is not failed for it — the budget is extended as
    /// markers are observed, and the totals are still reconciled.
    #[serde(default)]
    pub expected_tests: Option<u32>,
}

fn default_machine() -> String {
    "pc".to_string()
}

/// Device configuration.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct DeviceConfig {
    #[serde(default)]
    pub virtio_block: bool,
    #[serde(default)]
    pub virtio_net: bool,
    /// Attach the disposable FAT32 fixture on a third read-only virtio-blk
    /// device for the guest's filesystem gate.
    #[serde(default)]
    pub virtio_fatfs: bool,
    /// Attach a disposable, empty, *writable* FAT32 fixture on a fourth
    /// virtio-blk device, for the persistent-write checkpoint. Off by
    /// default; independent of `virtio_fatfs` (the existing read-only
    /// fixture and its rejection tests are unaffected either way).
    #[serde(default)]
    pub virtio_fatfs_rw: bool,
    /// Attach the disposable exFAT fixture (see `crate::exfat_fixture`) on a
    /// read-only virtio-blk function, for the exFAT arm of the guest's
    /// filesystem gate. Off by default; independent of `virtio_fatfs`.
    #[serde(default)]
    pub virtio_exfat: bool,
    /// Attach a disposable, empty, *writable* exFAT volume on a further
    /// virtio-blk function, for the writable-exFAT arm of the guest's
    /// filesystem gate (STORAGE-4). Off by default; independent of
    /// `virtio_exfat` (the read-only fixture and its rejection tests are
    /// unaffected either way).
    #[serde(default)]
    pub virtio_exfat_rw: bool,
    /// QEMU's educational device: a deterministic 1 MiB MMIO BAR for GPU
    /// enumeration and BAR-mapping tests.
    #[serde(default)]
    pub edu: bool,
    /// QEMU's PCI test device: deterministic MMIO and I/O BARs.
    #[serde(default)]
    pub pci_testdev: bool,
    /// Attach the AMD Raphael iGPU stand-in from our patched QEMU build
    /// (`-device amd-gfx-standin`). Only the custom QEMU built by
    /// `scripts/build-qemu-amdgpu-standin.sh` has this device; a stock QEMU
    /// rejects the argument, which is the intended signal.
    #[serde(default)]
    pub amd_gfx_standin: bool,
    /// Attach the NVIDIA GA102 GSP-RM stand-in from our patched QEMU build
    /// (`-device nv-gsp-standin`). Only the custom QEMU built by
    /// `scripts/build-qemu-amdgpu-standin.sh` has this device; a stock QEMU
    /// rejects the argument, which is the intended signal.
    #[serde(default)]
    pub nv_gsp_standin: bool,
    /// Attach an Intel IOMMU (VT-d) via `-device intel-iommu,intremap=on`.
    #[serde(default)]
    pub iommu: bool,
    /// Attach an AMD IOMMU (AMD-Vi) via `-device amd-iommu`.
    #[serde(default)]
    pub amd_iommu: bool,
}

/// Load a machine profile by name.
pub fn load_profile(name: &str) -> Result<MachineProfile, Box<dyn std::error::Error>> {
    let root = project_root();
    let path = root.join("tests/machines").join(format!("{name}.toml"));

    if !path.exists() {
        return Err(format!("machine profile not found: {name}").into());
    }

    let content = std::fs::read_to_string(&path)?;
    let profile: MachineProfile = toml::from_str(&content)?;
    Ok(profile)
}

/// List available machine profiles.
#[allow(dead_code)]
pub fn list_profiles() -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let root = project_root();
    let dir = root.join("tests/machines");

    if !dir.exists() {
        return Ok(Vec::new());
    }

    let mut profiles = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) == Some("toml") {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                profiles.push(stem.to_string());
            }
        }
    }

    profiles.sort();
    Ok(profiles)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `expected_tests` is optional: a profile that does not declare one still
    /// parses, and the caller falls back to the built-in default. No shipped
    /// profile declares it today — the suite size is the same on every
    /// machine — so the field's job is to let one override the budget when a
    /// profile is known to run a much larger or smaller suite.
    #[test]
    fn a_profile_without_expected_tests_parses() {
        let profile: MachineProfile =
            toml::from_str("name = \"smp1\"\nmemory_mb = 512\ncpus = 1\nmachine = \"pc\"\n")
                .expect("profile");
        assert_eq!(profile.cpus, 1);
        assert_eq!(profile.expected_tests, None);
    }

    #[test]
    fn a_declared_expected_tests_is_parsed() {
        let profile: MachineProfile =
            toml::from_str("name = \"big\"\nmemory_mb = 512\ncpus = 1\nexpected_tests = 400\n")
                .expect("profile");
        assert_eq!(profile.expected_tests, Some(400));
    }

    /// `boot` is optional and defaults to the battery, so every profile that
    /// does not name it is unchanged. `boot = "desktop"` asks for a desktop
    /// boot and reaches the QEMU config, which is the only place the guest can
    /// learn it.
    #[test]
    fn boot_defaults_to_the_battery_and_desktop_is_parsed() {
        let plain: MachineProfile =
            toml::from_str("name = \"p\"\nmemory_mb = 512\ncpus = 1\n").expect("profile");
        assert_eq!(plain.boot, BootMode::Selftest);

        let desktop: MachineProfile =
            toml::from_str("name = \"p\"\nmemory_mb = 512\ncpus = 1\nboot = \"desktop\"\n")
                .expect("profile");
        assert_eq!(desktop.boot, BootMode::Desktop);

        let mut config = crate::qemu::QemuConfig::default();
        config.apply_profile(&plain);
        assert!(!config.boot_desktop);
        config.apply_profile(&desktop);
        assert!(config.boot_desktop);
    }

    /// The two shipped desktop profiles: `desktop` boots the session without
    /// the battery, `gui` keeps the battery and carries the read-only fixture
    /// the GGUF gate needs.
    #[test]
    fn the_shipped_desktop_and_gui_profiles_are_what_they_say() {
        let desktop = load_profile("desktop").expect("desktop profile");
        assert_eq!(desktop.boot, BootMode::Desktop);

        let gui = load_profile("gui").expect("gui profile");
        assert_eq!(gui.boot, BootMode::Selftest);
        assert!(gui.devices.virtio_fatfs);
    }

    #[test]
    fn virtio_fatfs_parses_and_defaults_off() {
        let profile: MachineProfile =
            toml::from_str("name = \"p\"\nmemory_mb = 512\ncpus = 1\n").expect("profile");
        assert!(!profile.devices.virtio_fatfs);

        let profile: MachineProfile = toml::from_str(
            "name = \"p\"\nmemory_mb = 512\ncpus = 1\n\
             [devices]\nvirtio_fatfs = true\n",
        )
        .expect("profile");
        assert!(profile.devices.virtio_fatfs);

        let mut config = crate::qemu::QemuConfig::default();
        config.apply_profile(&profile);
        assert!(config.virtio_fatfs);
    }

    #[test]
    fn gpu_sim_profile_has_fatfs_and_both_test_devices() {
        let profile = load_profile("gpu-sim").expect("gpu-sim profile");
        assert!(profile.devices.virtio_fatfs);
        assert!(profile.devices.edu);
        assert!(profile.devices.pci_testdev);
        assert!(!profile.devices.virtio_fatfs_rw);
        assert!(!profile.devices.amd_gfx_standin);
        assert!(!profile.devices.nv_gsp_standin);

        let mut config = crate::qemu::QemuConfig::default();
        config.apply_profile(&profile);
        assert!(config.virtio_fatfs);
        assert!(config.edu);
        assert!(config.pci_testdev);
        assert!(!config.amd_gfx_standin);
        assert!(!config.nv_gsp_standin);
        assert_eq!(config.vfio_bdf, None);
    }

    /// The value only ever sizes the budget — it is never a pass condition.
    #[test]
    fn expected_tests_reaches_the_config_and_the_budget() {
        let mut config = crate::qemu::QemuConfig::default();
        config.apply_profile(&MachineProfile {
            name: "big".to_string(),
            memory_mb: 512,
            cpus: 1,
            machine: "pc".to_string(),
            display: None,
            devices: DeviceConfig::default(),
            expected_tests: Some(400),
            boot: BootMode::Selftest,
        });
        assert_eq!(config.expected_tests, Some(400));

        let wide =
            crate::timeout::TimeoutBudget::derive(&crate::timeout::BudgetInputs::new(1, 400));
        assert_eq!(config.budget().total, wide.total);
    }
}
