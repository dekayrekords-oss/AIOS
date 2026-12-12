//! Build orchestration: user programs → kernel → disk image.

use std::path::Path;
use std::process::Command;

/// Build all components in the correct order.
pub fn build_all() -> Result<(), Box<dyn std::error::Error>> {
    let root = project_root();
    let paths = crate::provenance::ArtifactPaths::resolve(&root);

    // Provenance gate (validation Checkpoint 1): build userspace WITHOUT the
    // `build-user.sh` copy first, and refuse to go on if any committed
    // `kernel/embedded` blob does not match the fresh output. The script would
    // otherwise overwrite a stale blob and silently mask drift between the
    // committed blob and the committed source. All logic lives in
    // `crate::provenance`; this build-file edit is shared-lane and flagged in
    // the validation ledger.
    crate::provenance::ensure_fresh_userspace(&root, &paths)?;

    println!("Building user programs...");
    build_user(&root, &paths)?;

    println!("Building kernel...");
    build_kernel(&root, &paths)?;

    println!("Creating disk image...");
    build_disk(&root, &paths)?;

    // Record the hashes of what this build produced (disk.img, kernel .efi,
    // embedded userspace, source digest, git/toolchain state) next to
    // disk.img; every run verifies the image it boots against this record.
    crate::provenance::record_build_provenance(&root, &paths)?;

    Ok(())
}

fn build_user(
    root: &Path,
    paths: &crate::provenance::ArtifactPaths,
) -> Result<(), Box<dyn std::error::Error>> {
    let status = Command::new("bash")
        .arg("scripts/build-user.sh")
        .env("CARGO_TARGET_DIR", &paths.target_dir)
        .current_dir(root)
        .status()?;

    if !status.success() {
        return Err("user program build failed".into());
    }
    Ok(())
}

fn build_kernel(
    root: &Path,
    paths: &crate::provenance::ArtifactPaths,
) -> Result<(), Box<dyn std::error::Error>> {
    let status = Command::new("bash")
        .arg("scripts/build.sh")
        .env("CARGO_TARGET_DIR", &paths.target_dir)
        .current_dir(root)
        .status()?;

    if !status.success() {
        return Err("kernel build failed".into());
    }
    Ok(())
}

fn build_disk(
    root: &Path,
    paths: &crate::provenance::ArtifactPaths,
) -> Result<(), Box<dyn std::error::Error>> {
    let status = Command::new("bash")
        .arg("scripts/mkdisk.sh")
        .env("CARGO_TARGET_DIR", &paths.target_dir)
        .current_dir(root)
        .status()?;

    if !status.success() {
        return Err("disk image creation failed".into());
    }
    Ok(())
}

/// Get the project root directory.
pub fn project_root() -> std::path::PathBuf {
    let dir = env!("CARGO_MANIFEST_DIR");
    Path::new(dir).parent().unwrap().to_path_buf()
}
