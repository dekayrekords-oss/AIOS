//! Build provenance: what bytes did we actually execute?
//!
//! The harness boots exactly one artifact chain per run:
//!
//!   user source -> user ELFs -> kernel/embedded/ blobs -> aios-kernel.efi
//!                                              -> resolved disk.img -> QEMU
//!
//! `scripts/build-user.sh` copies freshly built ELFs into `kernel/embedded/`
//! (a **tracked** directory) at build time. Because the copy overwrites the
//! committed bytes on every build, a stale committed blob is silently masked:
//! nothing would ever notice that the blob checked into git does not match the
//! user source committed next to it. That is gate risk R9 in `MASTER_PLAN.md`.
//!
//! This module closes the gap in both directions:
//!
//! * [`ensure_fresh_userspace`] builds userspace *without copying*, compares
//!   every committed `kernel/embedded` blob against the fresh output, and
//!   refuses to build a kernel from stale blobs.
//! * [`record_build_provenance`] writes the sha256 of `disk.img`, the packed
//!   kernel `.efi`, the source digest, the build route and the toolchain state
//!   to the adjacent `disk.img.provenance`; [`verify_boot_disk`] re-hashes the image a
//!   run is about to boot and refuses one whose bytes do not match that
//!   record. A run never boots an image whose provenance it cannot verify.
//!
//! Everything is pure over `(root, relative paths)` so the host suite can
//! exercise both gates against fabricated trees without launching a build or
//! a VM. The SHA-256 used throughout is embedded (no external dependency) and
//! pinned by the NIST test vectors below; the real tree's digests were
//! cross-checked against the system `shasum -a 256`.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Directory holding the committed userspace blobs the kernel embeds.
pub const EMBEDDED_REL: &str = "kernel/embedded";
/// Cargo release output for the freestanding user programs, relative to the
/// resolved Cargo target directory.
pub const USER_RELEASE_REL: &str = "x86_64-unknown-none/release";
/// Embedded name of the opt-in SSE2 imgfilter. It is not a cargo package and
/// it is not built with the default soft-float target. Rebuilding it needs
/// nightly (`cargo +nightly -Zbuild-std`), so a normal build keeps the
/// checked-in blob. Set `AIOS_USER_SSE2=1` to compile package `imgfilter`
/// against [`SSE2_TARGET_REL`] and install that ELF under this name.
pub const SSE2_EMBEDDED_NAME: &str = "imgfilter_sse2";
/// sha256 of the checked-in `kernel/embedded/imgfilter_sse2`.
///
/// The default freshness gate does not rebuild this ELF. It compares the
/// blob to this digest and refuses a mismatch, so a swapped image is not
/// trusted. Update this constant in the same commit that refreshes the blob
/// (`AIOS_USER_SSE2=1`).
pub const SSE2_EMBEDDED_SHA256: &str =
    "73ffaa6c4dd7bdfb27a00236b7b9e710fe588ecb54aeafcb604356dcaab43385";
const SSE2_REBUILD_ENV: &str = "AIOS_USER_SSE2";
const SSE2_PACKAGE: &str = "imgfilter";
const SSE2_TARGET_REL: &str = "targets/x86_64-aios-sse2.json";
const SSE2_TARGET_TRIPLE: &str = "x86_64-aios-sse2";
/// Kernel UEFI binary, relative to the resolved Cargo target directory.
pub const KERNEL_EFI_REL: &str = "x86_64-unknown-uefi/release/aios-kernel.efi";
/// Boot disk image name inside the resolved Cargo target directory.
pub const DISK_IMAGE_REL: &str = "disk.img";
/// Sidecar next to `disk.img` recording what produced it and from what source.
pub const DISK_PROVENANCE_REL: &str = "disk.img.provenance";
/// FAT path of the kernel EFI that OVMF executes.
pub const PACKED_EFI_PATH: &str = "EFI/BOOT/BOOTX64.EFI";

/// The artifact paths selected by `CARGO_TARGET_DIR`, with the same
/// `$ROOT/target` fallback and root-relative semantics as the build scripts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactPaths {
    pub target_dir: PathBuf,
    pub disk_image: PathBuf,
    pub disk_provenance: PathBuf,
}

impl ArtifactPaths {
    /// Resolve the current process's `CARGO_TARGET_DIR` once.
    pub fn resolve(root: &Path) -> Self {
        Self::from_env_value(root, std::env::var_os("CARGO_TARGET_DIR").as_deref())
    }

    /// Pure path resolver for host tests and explicit build orchestration.
    pub fn from_env_value(root: &Path, raw: Option<&OsStr>) -> Self {
        let target_dir = raw
            .filter(|value| !value.is_empty())
            .map_or_else(|| root.join("target"), |value| root.join(value));
        Self {
            disk_image: target_dir.join(DISK_IMAGE_REL),
            disk_provenance: target_dir.join(DISK_PROVENANCE_REL),
            target_dir,
        }
    }

    pub fn user_release(&self) -> PathBuf {
        self.target_dir.join(USER_RELEASE_REL)
    }

    pub fn kernel_efi(&self) -> PathBuf {
        self.target_dir.join(KERNEL_EFI_REL)
    }
}

// ---------------------------------------------------------------------------
// SHA-256 (embedded, dependency-free)
// ---------------------------------------------------------------------------

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

const H0: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

/// Raw SHA-256 of `input`, as 32 big-endian bytes.
pub fn sha256_bytes(input: &[u8]) -> [u8; 32] {
    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut msg = input.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut h = H0;
    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in w.iter_mut().enumerate().take(16) {
            *word = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let (mut a, mut b, mut c, mut d) = (h[0], h[1], h[2], h[3]);
        let (mut e, mut f, mut g, mut hh) = (h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// Hex sha256 of a byte slice.
pub fn sha256_hex(input: &[u8]) -> String {
    let mut hex = String::with_capacity(64);
    for b in sha256_bytes(input) {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}

/// Hex sha256 of a file's contents.
pub fn sha256_file(path: &Path) -> io::Result<String> {
    Ok(sha256_hex(&fs::read(path)?))
}

/// Hash the kernel EFI actually stored in the boot disk.
///
/// This reads `/EFI/BOOT/BOOTX64.EFI` through the same FAT implementation that
/// wrote the image. Access-date updates are disabled so provenance inspection
/// cannot change the bytes being certified.
pub fn packed_efi_sha256(disk_path: &Path) -> io::Result<String> {
    let mut disk = fs::File::open(disk_path)?;
    let filesystem = fatfs::FileSystem::new(
        &mut disk,
        fatfs::FsOptions::new().update_accessed_date(false),
    )
    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("parse boot disk: {e}")))?;
    let mut packed = Vec::new();
    filesystem
        .root_dir()
        .open_file(PACKED_EFI_PATH)
        .map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("open packed {PACKED_EFI_PATH}: {e}"),
            )
        })?
        .read_to_end(&mut packed)?;
    Ok(sha256_hex(&packed))
}

// ---------------------------------------------------------------------------
// Source-tree digest
// ---------------------------------------------------------------------------

/// Recursively collect `(relative path, absolute path)` for the regular files
/// under `dir`, skipping the `target` directories that hold build artifacts.
fn collect_under(dir: &Path, prefix: &str, out: &mut Vec<(String, PathBuf)>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy().into_owned();
        if name_str == "target" {
            continue;
        }
        let rel = if prefix.is_empty() {
            name_str.clone()
        } else {
            format!("{prefix}/{name_str}")
        };
        let path = entry.path();
        if path.is_dir() {
            collect_under(&path, &rel, out)?;
        } else {
            out.push((rel, path));
        }
    }
    Ok(())
}

/// Directories the boot artifact is built from.
///
/// Exported so the provenance stamp's idea of "dirty" is defined by the same
/// list as the digest's idea of "source" — see
/// `metadata::probe` and its `dirty_stamp_watches_exactly_what_the_digest_hashes`
/// test. A `target/` anywhere under these is skipped by `collect_under`.
pub const BUILD_INPUT_DIRS: &[&str] = &[
    "kernel",
    ".cargo",
    "tools/mkdisk",
    "storage/block",
    "storage/vfs",
    "storage/fatfs",
    "drivers/virtio-block",
    "drivers/ps2kbd",
    "desktop",
    "system/decision-engine/contracts",
    "user",
    "scripts",
];

/// Loose files the boot artifact is built from, same purpose as
/// [`BUILD_INPUT_DIRS`]. `rust-toolchain.toml` is here because the pin is part
/// of what makes an artifact attributable.
pub const BUILD_INPUT_FILES: &[&str] = &["Cargo.toml", "Cargo.lock", "rust-toolchain.toml"];

/// The build inputs as `git status` pathspecs.
///
/// Unmatched pathspecs are not an error for `git status` (measured: rc 0, empty
/// output), so a checkout without `scripts/` yet still probes correctly.
pub fn build_input_pathspecs() -> Vec<&'static str> {
    BUILD_INPUT_DIRS
        .iter()
        .chain(BUILD_INPUT_FILES.iter())
        .copied()
        .collect()
}

/// Deterministically list (relative path, file) for every source file that
/// contributes to the executed artifact chain.
///
/// Sorted by relative path, so a checkout assembled in any creation order on
/// any host yields the same digest. A directory that does not exist in the
/// checkout (no `scripts/`, no userspace yet) contributes nothing rather than
/// failing the scan.
///
/// The set must match what actually builds the artifact: the kernel crate
/// depends (by path) on `storage/block`, `storage/vfs`, `storage/fatfs` and
/// `drivers/virtio-block` (see `kernel/Cargo.toml`), so those trees are hashed
/// too — a source change there must invalidate the identity of every previously
/// built disk. `xtask/` and `docs/` are not build inputs of the boot artifact
/// and stay out; `user/target` and any crate-local `target/` hold build
/// artifacts and are skipped. The list itself is [`BUILD_INPUT_DIRS`] and
/// [`BUILD_INPUT_FILES`], shared with [`build_input_pathspecs`].
pub fn collect_source_files(root: &Path) -> io::Result<Vec<(String, PathBuf)>> {
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    for sub in BUILD_INPUT_DIRS {
        let dir = root.join(sub);
        if dir.is_dir() {
            collect_under(&dir, sub, &mut entries)?;
        }
    }
    for file in BUILD_INPUT_FILES {
        let path = root.join(file);
        if path.is_file() {
            entries.push((file.to_string(), path));
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(entries)
}

/// Content digest of the whole executing source tree: sha256 over the
/// `relpath\0hex\0` lines of [`collect_source_files`]. Complements the `git
/// branch/commit/dirty` record with an actual content fingerprint, and stays
/// meaningful even when no git metadata is available.
pub fn source_digest(root: &Path) -> io::Result<String> {
    let mut joined = String::new();
    for (rel, path) in collect_source_files(root)? {
        let hash = sha256_file(&path)?;
        joined.push_str(&rel);
        joined.push('\0');
        joined.push_str(&hash);
        joined.push('\n');
    }
    Ok(sha256_hex(joined.as_bytes()))
}

// ---------------------------------------------------------------------------
// Userspace drift gate
// ---------------------------------------------------------------------------

/// How a committed `kernel/embedded` blob relates to a fresh build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlobRelation {
    /// The committed blob matches the freshly built ELF byte for byte.
    Match { name: String },
    /// The committed blob differs from the freshly built result: the kernel
    /// would embed code its own source no longer produces.
    Stale {
        name: String,
        embedded_sha: String,
        built_sha: String,
    },
    /// No fresh build output to compare against (target cleaned out).
    Unverified { name: String },
    /// A freshly built program has no committed blob: the kernel would run
    /// without this program.
    Uninstalled { name: String },
}

impl BlobRelation {
    fn name(&self) -> &str {
        match self {
            BlobRelation::Match { name }
            | BlobRelation::Stale { name, .. }
            | BlobRelation::Unverified { name }
            | BlobRelation::Uninstalled { name } => name,
        }
    }
}

/// Read a directory's regular files, treating a missing directory as empty.
fn read_dir_regular(path: &Path) -> io::Result<Vec<(String, PathBuf)>> {
    let dir = match fs::read_dir(path) {
        Ok(dir) => dir,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut files = Vec::new();
    for entry in dir {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        files.push((
            entry.file_name().to_string_lossy().into_owned(),
            entry.path(),
        ));
    }
    Ok(files)
}

/// Does a file carry the ELF magic that marks a compiled program?
///
/// Cargo's dep-info `.d` and archive `.rlib` outputs share the release
/// directory with the user ELFs; only the ELFs are programs the kernel is
/// expected to embed.
pub fn is_elf_file(path: &Path) -> bool {
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    // The ELF magic plus a full identification header (EI_NIDENT is 16
    // bytes): a bare magic is a torn read, not a program.
    bytes.len() >= 16 && bytes[..4] == [0x7f, b'E', b'L', b'F']
}

/// Compare every committed embedded blob against the freshly built release
/// output, and report any freshly built ELF program the embedded tree does not
/// carry.
///
/// Pure over the two directories; does not build or copy anything. A cleaned
/// build output is an empty directory, not an error. Non-ELF release outputs
/// (cargo `.d` dep-info files, `.rlib` archives) are not programs and never
/// make a build look uninstalled.
pub fn compare_embedded_vs_release(
    embedded_dir: &Path,
    release_dir: &Path,
) -> io::Result<Vec<BlobRelation>> {
    let mut relations = Vec::new();
    let mut embedded_names = BTreeSet::new();

    for (name, blob) in read_dir_regular(embedded_dir)? {
        embedded_names.insert(name.clone());
        let built = release_dir.join(&name);
        if !built.is_file() {
            relations.push(BlobRelation::Unverified { name });
            continue;
        }
        let embedded_sha = sha256_file(&blob)?;
        let built_sha = sha256_file(&built)?;
        if embedded_sha == built_sha {
            relations.push(BlobRelation::Match { name });
        } else {
            relations.push(BlobRelation::Stale {
                name,
                embedded_sha,
                built_sha,
            });
        }
    }

    for (name, path) in read_dir_regular(release_dir)? {
        if !embedded_names.contains(&name) && is_elf_file(&path) {
            relations.push(BlobRelation::Uninstalled { name });
        }
    }

    relations.sort_by(|a, b| a.name().cmp(b.name()));
    Ok(relations)
}

/// Refuse a kernel build whose embedded userspace does not match a fresh
/// build.
///
/// `Stale`, `Unverified`, and `Uninstalled` relations are hard errors: the
/// alternative is silently executing a previous or uncertified artifact.
pub fn gate_embedded_userspace(root: &Path, paths: &ArtifactPaths) -> Result<(), String> {
    let mut relations =
        compare_embedded_vs_release(&root.join(EMBEDDED_REL), &paths.user_release())
            .map_err(|e| format!("userspace provenance scan failed: {e}"))?;
    // The SSE2 blob is not produced by the default target, so the default
    // release dir has no file of that name. Drop that unverified row and
    // compare it with the SSE2 target output instead.
    relations.retain(|relation| relation.name() != SSE2_EMBEDDED_NAME);

    let mut problems: Vec<String> = Vec::new();
    verify_sse2_blob(root, paths, &mut problems)?;
    for relation in &relations {
        match relation {
            BlobRelation::Stale {
                name,
                embedded_sha,
                built_sha,
            } => {
                problems.push(format!(
                    "kernel/embedded/{name} is stale (committed {embedded_sha}, fresh build \
                     {built_sha}); re-run ./scripts/build-user.sh and commit the refreshed blob"
                ));
            }
            BlobRelation::Uninstalled { name } => {
                problems.push(format!(
                    "freshly built program {name} is not installed in kernel/embedded/; the \
                     kernel would run without it; re-run ./scripts/build-user.sh and commit the blob"
                ));
            }
            BlobRelation::Unverified { name } => {
                problems.push(format!(
                    "kernel/embedded/{name} could not be verified: no fresh ELF exists in {}; \
                     re-run ./scripts/build-user.sh so every embedded program has a fresh build output",
                    paths.user_release().display()
                ));
            }
            BlobRelation::Match { .. } => {}
        }
    }

    if problems.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "userspace provenance gate FAILED ({} problem(s)):\n  - {}",
            problems.len(),
            problems.join("\n  - ")
        ))
    }
}

/// The package names `ensure_fresh_userspace` must build.
///
/// Derived from the embedded tree rather than a second literal list: the blobs
/// the kernel embeds *are* the crates the gate rebuilds, so a program cannot
/// drop out of freshness coverage simply by not being added to another list.
/// [`SSE2_EMBEDDED_NAME`] is the exception: it is the same `imgfilter` crate
/// built for the SSE2 target. The default gate checks it against
/// [`SSE2_EMBEDDED_SHA256`] instead of rebuilding it. [`build_sse2_imgfilter`]
/// runs only when `AIOS_USER_SSE2=1`.
/// Non-ELF files are skipped for the same reason the release side skips them --
/// only an ELF is a program the kernel can run.
///
/// An empty tree is a refusal, not a vacuous pass: a gate that builds nothing
/// would then compare an empty release directory against an empty embedded
/// directory and report no problems.
fn userspace_build_packages(embedded_dir: &Path) -> Result<Vec<String>, String> {
    let mut names = read_dir_regular(embedded_dir)
        .map_err(|e| format!("could not list {}: {e}", embedded_dir.display()))?
        .into_iter()
        .filter(|(_, path)| is_elf_file(path))
        .map(|(name, _)| name)
        .filter(|name| name != SSE2_EMBEDDED_NAME)
        .collect::<Vec<_>>();
    names.sort();
    if names.is_empty() {
        return Err(format!(
            "{} holds no embedded ELF programs, so the userspace freshness gate would build \
             nothing and compare nothing",
            embedded_dir.display()
        ));
    }
    Ok(names)
}

/// Build userspace from the current source, then run the drift gate.
///
/// Builds but does **not** copy, so a drift can be reported before
/// `scripts/build-user.sh` overwrites the committed blobs and masks it.
pub fn ensure_fresh_userspace(root: &Path, paths: &ArtifactPaths) -> Result<(), String> {
    let packages = userspace_build_packages(&root.join(EMBEDDED_REL))?;
    let mut args: Vec<String> = vec!["build".to_string()];
    for name in &packages {
        args.push("-p".to_string());
        args.push(name.clone());
    }
    args.extend([
        "--target".to_string(),
        "x86_64-unknown-none".to_string(),
        "--release".to_string(),
        "--target-dir".to_string(),
        paths.target_dir.to_string_lossy().into_owned(),
    ]);
    let status = Command::new("cargo")
        // One root workspace owns every crate, so this gate runs at the repo
        // root and names the packages instead of scoping to a nested `user/`
        // workspace. The nested workspace made `system/decision-engine/contracts`
        // a *foreign* path dependency of `schedtask`, and Cargo folds a foreign
        // dependency's absolute path into StableCrateId -> `-C metadata` -> CGU
        // name hash -> linked bytes. Two checkouts of identical source then
        // produced schedtask binaries differing in 302 bytes, which made this
        // gate's "fresh build" reference itself path-dependent. A workspace
        // *member* has no such path in its stable crate id, so membership is
        // what removes the dependency on the checkout location. Measured
        // 2026-10-07 at 168665e; see docs/SPACE_BUNNY_PROGRESS.md.
        .args(&args)
        .current_dir(root)
        // Must exactly match the flags scripts/build-user.sh sets via
        // CARGO_BUILD_RUSTFLAGS. That env var used to *override*
        // `user/.cargo/config.toml`'s `[build] rustflags` (env beats config);
        // with one root workspace the cwd is the repo root, cargo never looks
        // in `user/`, and the file is not read at all -- so these three flags
        // now exist only here and only in the script. Either site missing one
        // makes this gate's "fresh" reference build drift from the committed
        // blob on that flag alone, which is exactly how it was first found.
        // Measured 2026-09-23 across two checkout paths
        // (artifacts/qoder-integ-20260922/p2-identity-*.txt): with the remap on
        // both build sites the committed blobs, the kernel EFI and the disk
        // image are byte-identical, and cargo's `-C metadata` for these crates
        // does not vary with the path -- so this gate's comparison holds across
        // checkouts, not only within one. It does not certify across hosts: the
        // kernel EFI embeds the crates.io registry paths of the toolchain that
        // built it, so a different CARGO_HOME is a different identity.
        .env("CARGO_BUILD_RUSTFLAGS", user_rustflags(root))
        .status()
        .map_err(|e| format!("could not run userspace build: {e}"))?;
    if !status.success() {
        return Err(format!("userspace build failed (status {status})"));
    }
    // Nightly plus rust-src is required to rebuild this one ELF. Hosts that
    // do not have it, meow's remote-gate included, keep the checked-in blob
    // and the hash check below refuses a blob that is not the recorded one.
    if sse2_rebuild_requested() {
        build_sse2_imgfilter(root, paths)?;
    }
    gate_embedded_userspace(root, paths)
}

fn sse2_rebuild_requested() -> bool {
    std::env::var(SSE2_REBUILD_ENV).ok().as_deref() == Some("1")
}

/// The checked-in SSE2 image is trusted only when its sha256 is the recorded
/// digest. A fresh nightly build is compared too, and only when one was
/// requested, so a leftover `target/user-sse2` tree cannot force every host
/// to rebuild.
fn verify_sse2_blob(
    root: &Path,
    paths: &ArtifactPaths,
    problems: &mut Vec<String>,
) -> Result<(), String> {
    let sse2_blob = root.join(EMBEDDED_REL).join(SSE2_EMBEDDED_NAME);
    if !sse2_blob.is_file() {
        // Synthetic provenance fixtures have no SSE2 target, so a missing
        // image there is not this blob. A tree that carries the target spec
        // is this repo: a deleted image would otherwise die later as a raw
        // `include_bytes!` error.
        if root.join(SSE2_TARGET_REL).is_file() {
            problems.push(format!(
                "kernel/embedded/{SSE2_EMBEDDED_NAME} is missing; restore the recorded \
                 image, or set {SSE2_REBUILD_ENV}=1 and commit the blob plus \
                 SSE2_EMBEDDED_SHA256. A missing file fails kernel `include_bytes!` \
                 with a raw rustc error"
            ));
        }
        return Ok(());
    }
    let embedded_sha = sha256_file(&sse2_blob).map_err(|e| e.to_string())?;
    if embedded_sha != SSE2_EMBEDDED_SHA256 {
        problems.push(format!(
            "kernel/embedded/{SSE2_EMBEDDED_NAME} does not match the recorded hash \
             (blob {embedded_sha}, recorded {SSE2_EMBEDDED_SHA256}); a normal build \
             does not rebuild this image, so a different blob is untrusted. Restore \
             the recorded image, or set {SSE2_REBUILD_ENV}=1 and update \
             SSE2_EMBEDDED_SHA256 in the same commit"
        ));
    }
    if !sse2_rebuild_requested() {
        return Ok(());
    }
    let built = sse2_built_elf(paths);
    if !built.is_file() {
        problems.push(format!(
            "kernel/embedded/{SSE2_EMBEDDED_NAME} could not be verified: {SSE2_REBUILD_ENV}=1 \
             but no fresh ELF at {}; re-run ./scripts/build-user.sh with {SSE2_REBUILD_ENV}=1",
            built.display()
        ));
        return Ok(());
    }
    let built_sha = sha256_file(&built).map_err(|e| e.to_string())?;
    if embedded_sha != built_sha {
        problems.push(format!(
            "kernel/embedded/{SSE2_EMBEDDED_NAME} is stale (committed {embedded_sha}, fresh \
             SSE2 build {built_sha}); re-run ./scripts/build-user.sh with {SSE2_REBUILD_ENV}=1 \
             and commit the refreshed blob plus SSE2_EMBEDDED_SHA256"
        ));
    }
    Ok(())
}

fn user_rustflags(root: &Path) -> String {
    format!(
        "-C panic=abort -C relocation-model=static -C opt-level=3 --remap-path-prefix={}=/aios",
        root.display()
    )
}

/// Rebuild the SSE2 imgfilter into its own target dir and leave the default
/// `x86_64-unknown-none` release tree untouched.
fn build_sse2_imgfilter(root: &Path, paths: &ArtifactPaths) -> Result<(), String> {
    let blob = root.join(EMBEDDED_REL).join(SSE2_EMBEDDED_NAME);
    if !blob.is_file() {
        return Err(format!(
            "kernel/embedded/{SSE2_EMBEDDED_NAME} is missing; {SSE2_REBUILD_ENV}=1 cannot \
             rebuild over an absent image. Restore the recorded blob first"
        ));
    }
    let target = root.join(SSE2_TARGET_REL);
    if !target.is_file() {
        return Err(format!(
            "SSE2 target spec {} is missing; imgfilter_sse2 cannot be rebuilt",
            target.display()
        ));
    }
    let dir = paths.target_dir.join("user-sse2");
    let args = [
        "build",
        "-p",
        SSE2_PACKAGE,
        "--target",
        target.to_str().ok_or("SSE2 target path is not utf-8")?,
        "--release",
        "--target-dir",
        dir.to_str().ok_or("SSE2 target dir is not utf-8")?,
    ];
    let status = Command::new("cargo")
        .args([
            "+nightly",
            "-Zjson-target-spec",
            "-Zbuild-std=core,compiler_builtins",
        ])
        .args(args)
        .current_dir(root)
        .env("CARGO_BUILD_RUSTFLAGS", user_rustflags(root))
        .status()
        .map_err(|e| format!("could not run SSE2 userspace build: {e}"))?;
    if !status.success() {
        return Err(format!("SSE2 userspace build failed (status {status})"));
    }
    Ok(())
}

fn sse2_built_elf(paths: &ArtifactPaths) -> PathBuf {
    paths
        .target_dir
        .join("user-sse2")
        .join(SSE2_TARGET_TRIPLE)
        .join("release")
        .join(SSE2_PACKAGE)
}

// ---------------------------------------------------------------------------
// Boot-image provenance record
// ---------------------------------------------------------------------------

/// Version line of an installed toolchain binary, or `unavailable`. Read-only.
pub fn tool_version(bin: &str) -> String {
    Command::new(bin)
        .arg("--version")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .unwrap_or_else(|| "unavailable".to_string())
}

/// `rustc`/`cargo` version lines recorded in a provenance sidecar.
pub fn toolchain_lines() -> String {
    format!(
        "rustc={}\ncargo={}\n",
        tool_version("rustc"),
        tool_version("cargo")
    )
}

/// The environment variable that selects which kernel `scripts/build.sh` builds.
///
/// That script is the only place the kernel is compiled, and `kbd-telemetry`
/// (declared in `kernel/Cargo.toml`) is the only feature it can add. The value
/// lives in the environment, so it is not a build input and no `source_digest`
/// can see it: measured at `a1e1a57` the two routes produce EFIs of 2022400 and
/// 2051584 bytes from the same commit, the same `source_digest` and the same
/// recorded `git_dirty=1`.
pub const KERNEL_ROUTE_ENV: &str = "KBD_TELEMETRY";

/// The route with no kernel features added.
pub const KERNEL_ROUTE_DEFAULT: &str = "default";

/// The route that adds `--features kbd-telemetry`.
pub const KERNEL_ROUTE_KBD_TELEMETRY: &str = "kbd-telemetry";

/// Which kernel route `scripts/build.sh` would take for this value of
/// [`KERNEL_ROUTE_ENV`], or why it refuses to pick one.
///
/// Pure over the value rather than reading the environment, so the host suite
/// pins the vocabulary without mutating process state. `scripts/build.sh`
/// mirrors this rule over a `case` on the same variable, and its header names
/// this function; the four accepted spellings are pinned here by
/// `kernel_route_of_resolves_every_accepted_spelling`.
pub fn kernel_route_of(raw: Option<&str>) -> Result<&'static str, String> {
    match raw {
        None | Some("") | Some("0") => Ok(KERNEL_ROUTE_DEFAULT),
        Some("1") => Ok(KERNEL_ROUTE_KBD_TELEMETRY),
        Some(other) => Err(format!(
            "{KERNEL_ROUTE_ENV}={other:?} is not one of the recorded spellings (unset, \"\", \
             \"0\", \"1\"); this build either has the kbd-telemetry recorder or does not, and \
             guessing which would misattribute the bytes -- see scripts/build.sh"
        )),
    }
}

/// The route the current process environment selects.
///
/// Called at mint time, in the same process whose environment `build_kernel`
/// passes to `scripts/build.sh` through the inherited env, so the recorded
/// route and the built bytes have one source rather than two that must agree.
pub fn kernel_route_now() -> Result<&'static str, String> {
    kernel_route_of(std::env::var(KERNEL_ROUTE_ENV).ok().as_deref())
}

/// Record what produced the resolved `disk.img` and from what source.
///
/// Writes the adjacent `disk.img.provenance` sidecar (overwriting it) with:
///   * `disk_image_sha256` / `kernel_efi_sha256` — the exact bytes executed;
///     the EFI hash is extracted from the FAT image, not merely read from a
///     neighboring build-output path,
///   * one `embedded_<name>=<sha>` line per committed userspace blob,
///   * `source_digest` — the content fingerprint of the executing source,
///   * `kernel_route` — which feature route of `scripts/build.sh` produced the
///     EFI, because the variable that selects it is not a build input and so
///     cannot appear in `source_digest`,
///   * the git branch/commit/dirty state, and
///   * the `rustc`/`cargo` versions that built it.
///
/// The packed EFI must equal the fresh build output. A mismatch is a hard
/// failure before any sidecar is published.
///
/// Returns the sidecar path.
pub fn record_build_provenance(root: &Path, paths: &ArtifactPaths) -> io::Result<PathBuf> {
    let route = kernel_route_now().map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    record_build_provenance_at(root, paths, &route)
}

fn record_build_provenance_at(
    root: &Path,
    paths: &ArtifactPaths,
    route: &str,
) -> io::Result<PathBuf> {
    let disk = &paths.disk_image;
    let efi = paths.kernel_efi();
    if !disk.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("boot disk does not exist: {}", disk.display()),
        ));
    }
    if !efi.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("fresh kernel EFI does not exist: {}", efi.display()),
        ));
    }

    let fresh_efi_hash = sha256_file(&efi)?;
    let packed_efi_hash = packed_efi_sha256(disk)?;
    if packed_efi_hash != fresh_efi_hash {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "packed kernel EFI {PACKED_EFI_PATH} in {} has sha256 {packed_efi_hash}, but \
                 fresh build {} has sha256 {fresh_efi_hash}; refusing to publish provenance \
                 for a stale kernel image",
                disk.display(),
                efi.display()
            ),
        ));
    }
    let disk_hash = sha256_file(disk)?;
    let mut text = String::new();
    text.push_str(&format!("disk_image_sha256={disk_hash}\n"));
    text.push_str(&format!("kernel_efi_sha256={packed_efi_hash}\n"));

    let mut relations =
        compare_embedded_vs_release(&root.join(EMBEDDED_REL), &paths.user_release())?;
    relations.sort_by(|a, b| a.name().cmp(b.name()));
    for relation in &relations {
        if let BlobRelation::Match { name } = relation {
            let path = root.join(EMBEDDED_REL).join(name);
            text.push_str(&format!("embedded_{name}={}\n", sha256_file(&path)?));
        }
    }

    text.push_str(&format!("kernel_route={route}\n"));
    text.push_str(&format!("source_digest={}\n", source_digest(root)?));
    text.push_str(&crate::metadata::git_state().to_text());
    text.push_str(&toolchain_lines());

    let sidecar = &paths.disk_provenance;
    fs::write(sidecar, text)?;
    Ok(sidecar.clone())
}

/// Parse a provenance sidecar into `key=value` pairs.
pub fn parse_build_provenance(text: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in text.lines() {
        if let Some((key, value)) = line.split_once('=') {
            map.insert(key.trim().to_string(), value.trim().to_string());
        }
    }
    map
}

/// Refuse to boot an image whose bytes do not match its provenance record.
///
/// Called on the per-run copy of the disk image right before launch. A missing
/// sidecar or a missing `disk_image_sha256` record is a hard error (the image
/// cannot be certified), never a silent pass.
pub fn verify_boot_disk(disk_path: &Path, sidecar_path: &Path) -> Result<(), String> {
    if !disk_path.is_file() {
        return Err(format!("boot disk does not exist: {}", disk_path.display()));
    }
    let text = fs::read_to_string(sidecar_path).map_err(|_| {
        format!(
            "boot-disk provenance {} not found; run `cargo xtask build` so the image can be certified",
            sidecar_path.display()
        )
    })?;
    let map = parse_build_provenance(&text);
    let recorded = map
        .get("disk_image_sha256")
        .ok_or_else(|| format!("{} has no disk_image_sha256 record", sidecar_path.display()))?;
    let actual = sha256_file(disk_path).map_err(|e| format!("could not hash boot disk: {e}"))?;
    if recorded != &actual {
        return Err(format!(
            "boot disk {} does not match its provenance record: recorded {recorded}, actual \
             {actual}; re-run `cargo xtask build` (the image on disk is not the certified one)",
            disk_path.display()
        ));
    }
    Ok(())
}

/// Bind a build's output to the *source it was actually built from*.
///
/// The artifact-chain guarantee has two halves:
///
/// * [`verify_boot_disk`] certifies that the bytes about to boot are exactly
///   the bytes a build produced;
/// * this gate certifies that the build they came from was produced from the
///   source the tree *currently* claims.
///
/// It rejects a launch when the recorded `source_digest` no longer matches a
/// fresh digest of the tree (any build input changed after the build), when the
/// recorded `git_commit` differs from the current HEAD (a ref moved between
/// build and launch), or when the recorded `kernel_route` is not the route the
/// current environment selects or is absent altogether -- the feature switch is
/// environment, not source, so `source_digest` cannot have seen it, and a record
/// without the field says nothing about which route its bytes carry. In every
/// case the old artifact is **not** relabeled as
/// the new source — the run is refused and told to rebuild. Like every other
/// provenance failure this is a hard error, kept distinct from any guest
/// failure the suite might report later.
///
/// The git comparison uses a fresh [`crate::metadata::probe`] of `root`, not
/// the per-process cached state, so this gate also protects cross-process reuse
/// of a disk built by an earlier `cargo xtask build`. Within a single
/// acceptance process the build-time identity is frozen anyway (the crate
/// caches one git probe for its whole lifetime and never re-probes), which is
/// what stops a ref moving *mid-run* from relabeling old artifacts.
pub fn verify_source_identity(root: &Path, sidecar_path: &Path) -> Result<(), String> {
    let now_route = kernel_route_now()?;
    verify_source_identity_at(root, sidecar_path, now_route)
}

/// [`verify_source_identity`] with the caller's resolved route, so the host
/// suite can drive both routes without mutating process environment.
fn verify_source_identity_at(
    root: &Path,
    sidecar_path: &Path,
    now_route: &'static str,
) -> Result<(), String> {
    let text = fs::read_to_string(sidecar_path).map_err(|_| {
        format!(
            "source-identity record {} not found; run `cargo xtask build`",
            sidecar_path.display()
        )
    })?;
    let map = parse_build_provenance(&text);

    // The route is checked first: it is the only input this gate reads from the
    // environment rather than from the tree, so it can disagree with the
    // artifact while every tree-derived field still matches. A sidecar with no
    // `kernel_route` line was minted before the route was recorded, which says
    // nothing about which route it used -- both routes were writable then -- so
    // absence cannot be defaulted to `default` and is refused on its own.
    let recorded_route = map.get("kernel_route").ok_or_else(|| {
        format!(
            "{} records no kernel_route, so it cannot say which feature set its bytes carry \
             (a record minted before the route was recorded); re-run `cargo xtask build`",
            sidecar_path.display()
        )
    })?;
    if recorded_route != now_route {
        return Err(format!(
            "build route mismatch: this artifact was built with kernel_route={recorded_route} \
             while {KERNEL_ROUTE_ENV} now selects {now_route}; booting it would report \
             {recorded_route}-route guest evidence under a {now_route} label -- either set \
             {KERNEL_ROUTE_ENV} to match the artifact or re-run `cargo xtask build` for the \
             route you intend to test"
        ));
    }

    let recorded_src = map
        .get("source_digest")
        .ok_or_else(|| format!("{} has no source_digest record", sidecar_path.display()))?;
    let now_src =
        source_digest(root).map_err(|e| format!("could not hash the source tree: {e}"))?;
    if recorded_src != &now_src {
        return Err(format!(
            "source changed since this artifact was built (recorded source_digest {recorded_src}, \
             current {now_src}); the tree no longer produces those bytes — re-run `cargo xtask build`"
        ));
    }

    let state = crate::metadata::probe(root);
    if let Some(now_commit) = state.commit.as_deref() {
        let recorded_commit = map
            .get("git_commit")
            .map(String::as_str)
            .unwrap_or("unknown");
        if recorded_commit != now_commit {
            return Err(format!(
                "build-time git commit {recorded_commit} does not match current HEAD \
                 {now_commit}; a ref moved between build and launch, so this artifact cannot be \
                 certified as the current source — re-run `cargo xtask build` (never rebuild refs \
                 in place to relabel artifacts)"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_tree(name: &str) -> PathBuf {
        let dir = crate::run::temp_base().join(format!(
            "aios-provenance-{}-{}-{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).expect("create tree");
        dir
    }

    fn write(root: &Path, rel: &str, bytes: &[u8]) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).expect("mkdir");
        fs::write(path, bytes).expect("write");
    }

    fn paths(root: &Path) -> ArtifactPaths {
        ArtifactPaths::from_env_value(root, None)
    }

    fn gate(root: &Path) -> Result<(), String> {
        gate_embedded_userspace(root, &paths(root))
    }

    fn record(root: &Path) -> io::Result<PathBuf> {
        record_build_provenance_at(root, &paths(root), KERNEL_ROUTE_DEFAULT)
    }

    fn write_fat_disk(path: &Path, efi: &[u8]) {
        use std::io::Write;

        fs::create_dir_all(path.parent().unwrap()).expect("mkdir");
        let mut disk = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .expect("create disk");
        disk.set_len(2 * 1024 * 1024).expect("size disk");
        fatfs::format_volume(&mut disk, fatfs::FormatVolumeOptions::new()).expect("format disk");
        let filesystem =
            fatfs::FileSystem::new(&mut disk, fatfs::FsOptions::new()).expect("open disk");
        let root = filesystem.root_dir();
        let efi_dir = root.create_dir("EFI").expect("create EFI");
        let boot_dir = efi_dir.create_dir("BOOT").expect("create BOOT");
        let mut packed = boot_dir
            .create_file("BOOTX64.EFI")
            .expect("create EFI file");
        packed.write_all(efi).expect("write EFI");
        packed.flush().expect("flush EFI");
    }

    /// A fabricated repo whose build outputs match their committed blobs.
    fn matched_tree(root: &Path) {
        write(root, "user/Cargo.toml", b"[workspace]\n");
        write(root, "user/src/hello.rs", b"fn main() {}\n");
        write(root, "kernel/src/main.rs", b"fn main() {}\n");
        let blob = b"ELF-HELLO-V1";
        write(root, "target/x86_64-unknown-none/release/hello", blob);
        write(
            root,
            "target/x86_64-unknown-none/release/primes",
            b"ELF-PRIMES-V1",
        );
        write(root, "kernel/embedded/hello", blob);
        write(root, "kernel/embedded/primes", b"ELF-PRIMES-V1");
        write(root, "Cargo.toml", b"[workspace]\n");
        write(root, "Cargo.lock", b"# lock\n");
    }

    // ---------------------------------------------------------------- hashing

    #[test]
    fn sha256_matches_the_nist_vectors() {
        // NIST FIPS 180-2 / 180-4 examples.
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        let million_a = vec![b'a'; 1_000_000];
        assert_eq!(
            sha256_hex(&million_a),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    #[test]
    fn sha256_file_matches_sha256_hex_of_contents() {
        let root = temp_tree("filehash");
        write(
            &root,
            "f.bin",
            b"the quick brown fox jumps over the lazy dog",
        );
        assert_eq!(
            sha256_file(&root.join("f.bin")).unwrap(),
            sha256_hex(b"the quick brown fox jumps over the lazy dog")
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn sha256_changes_when_content_changes() {
        assert_ne!(sha256_hex(b"v1"), sha256_hex(b"v2"));
    }

    // -------------------------------------------------------- source digest

    #[test]
    fn source_digest_is_deterministic_across_creation_order() {
        // Two trees with identical content inserted in a different order must
        // produce the same digest: read_dir order must not leak into the hash.
        let a = temp_tree("digest-a");
        matched_tree(&a);
        write(&a, "kernel/src/extra.rs", b"fn x(){}");
        let d_a = source_digest(&a).unwrap();

        let b = temp_tree("digest-b");
        write(&b, "Cargo.lock", b"# lock\n");
        write(&b, "Cargo.toml", b"[workspace]\n");
        write(&b, "kernel/src/extra.rs", b"fn x(){}");
        write(&b, "kernel/src/main.rs", b"fn main() {}\n");
        write(&b, "kernel/embedded/primes", b"ELF-PRIMES-V1");
        write(&b, "kernel/embedded/hello", b"ELF-HELLO-V1");
        write(&b, "user/src/hello.rs", b"fn main() {}\n");
        write(&b, "user/Cargo.toml", b"[workspace]\n");
        write(
            &b,
            "target/x86_64-unknown-none/release/hello",
            b"ELF-HELLO-V1",
        );
        let d_b = source_digest(&b).unwrap();

        assert_eq!(d_a, d_b);
        fs::remove_dir_all(&a).ok();
        fs::remove_dir_all(&b).ok();
    }

    #[test]
    fn source_digest_covers_build_configuration_and_image_builder() {
        let root = temp_tree("build-inputs");
        matched_tree(&root);
        for rel in [
            "kernel/Cargo.toml",
            "kernel/build.rs",
            ".cargo/config.toml",
            "rust-toolchain.toml",
            "tools/mkdisk/Cargo.toml",
            "tools/mkdisk/src/main.rs",
        ] {
            let before = source_digest(&root).unwrap();
            write(&root, rel, b"initial input");
            let added = source_digest(&root).unwrap();
            assert_ne!(before, added, "{rel}");
            write(&root, rel, b"changed input");
            assert_ne!(added, source_digest(&root).unwrap(), "{rel}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn source_digest_changes_with_source_content() {
        let root = temp_tree("digest-change");
        matched_tree(&root);
        let before = source_digest(&root).unwrap();

        write(&root, "user/src/hello.rs", b"fn main() { println!(); }\n");
        let after = source_digest(&root).unwrap();
        assert_ne!(before, after);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn source_digest_ignores_build_artifacts() {
        let root = temp_tree("digest-skip");
        matched_tree(&root);
        let before = source_digest(&root).unwrap();

        // Junk written into an existing target/ directory must not matter —
        // both under user/ and under kernel/src/.
        write(
            &root,
            "target/x86_64-unknown-none/release/hello",
            b"DIFFERENT BYTES",
        );
        write(&root, "kernel/src/target/scratch.bin", b"junk");
        let after = source_digest(&root).unwrap();
        assert_eq!(before, after);
        fs::remove_dir_all(&root).ok();
    }

    // -------------------------------------------------------- target paths

    #[test]
    fn artifact_paths_resolve_unset_empty_relative_and_absolute_targets() {
        let root = temp_tree("artifact-paths");
        let default = ArtifactPaths::from_env_value(&root, None);
        assert_eq!(default.target_dir, root.join("target"));
        assert_eq!(default.disk_image, root.join("target/disk.img"));
        assert_eq!(
            default.disk_provenance,
            root.join("target/disk.img.provenance")
        );
        assert_eq!(
            default.user_release(),
            root.join("target/x86_64-unknown-none/release")
        );
        assert_eq!(
            default.kernel_efi(),
            root.join("target/x86_64-unknown-uefi/release/aios-kernel.efi")
        );

        let empty = ArtifactPaths::from_env_value(&root, Some(OsStr::new("")));
        assert_eq!(empty, default);

        let relative = ArtifactPaths::from_env_value(&root, Some(OsStr::new("custom target")));
        assert_eq!(relative.target_dir, root.join("custom target"));
        assert_eq!(relative.disk_image, root.join("custom target/disk.img"));
        assert_eq!(
            relative.kernel_efi(),
            root.join("custom target/x86_64-unknown-uefi/release/aios-kernel.efi")
        );

        let absolute = ArtifactPaths::from_env_value(&root, Some(OsStr::new("/tmp/aios-target")));
        assert_eq!(absolute.target_dir, PathBuf::from("/tmp/aios-target"));
        assert_eq!(
            absolute.disk_provenance,
            PathBuf::from("/tmp/aios-target/disk.img.provenance")
        );
        fs::remove_dir_all(&root).ok();
    }

    // -------------------------------------------------------- drift gate

    #[test]
    fn embedded_matching_fresh_build_passes_the_gate() {
        let root = temp_tree("gate-ok");
        matched_tree(&root);
        assert_eq!(gate(&root), Ok(()));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn the_gate_uses_the_selected_target_not_default_target_leftovers() {
        let root = temp_tree("gate-alt-target");
        matched_tree(&root);
        let alternate = ArtifactPaths::from_env_value(&root, Some(OsStr::new("target-alt")));
        write(
            &root,
            "target-alt/x86_64-unknown-none/release/hello",
            b"ELF-HELLO-V1",
        );
        write(
            &root,
            "target-alt/x86_64-unknown-none/release/primes",
            b"ELF-PRIMES-V1",
        );
        assert_eq!(gate_embedded_userspace(&root, &alternate), Ok(()));

        // Default-target bytes are irrelevant when another target is selected.
        write(
            &root,
            "target/x86_64-unknown-none/release/hello",
            b"STALE-DEFAULT-TARGET",
        );
        assert_eq!(gate_embedded_userspace(&root, &alternate), Ok(()));

        // But stale bytes in the selected target still fail.
        write(
            &root,
            "target-alt/x86_64-unknown-none/release/hello",
            b"STALE-ALTERNATE-TARGET",
        );
        let err = gate_embedded_userspace(&root, &alternate).unwrap_err();
        assert!(err.contains("kernel/embedded/hello"), "unhelpful: {err}");
        assert!(err.contains("stale"), "unhelpful: {err}");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_source_change_without_refresh_fails_the_gate() {
        // A stale committed blob means the kernel embeds code its own source
        // no longer produces: exactly the "previous artifact" the gate exists
        // to stop. Simulated here by rewriting the fresh build output while
        // leaving the committed kernel/embedded blob untouched.
        let root = temp_tree("gate-stale");
        matched_tree(&root);
        write(
            &root,
            "target/x86_64-unknown-none/release/hello",
            b"ELF-HELLO-V2-COPIED-NOWHERE",
        );

        let err = gate(&root).unwrap_err();
        assert!(err.contains("kernel/embedded/hello"), "unhelpful: {err}");
        assert!(err.contains("stale"), "unhelpful: {err}");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_fresh_copy_passes_again_after_a_source_change() {
        let root = temp_tree("gate-refresh");
        matched_tree(&root);
        write(
            &root,
            "target/x86_64-unknown-none/release/hello",
            b"ELF-HELLO-V2",
        );
        assert!(gate(&root).is_err());

        // The fix: copy the fresh output into the committed blob and rebuild.
        write(&root, "kernel/embedded/hello", b"ELF-HELLO-V2");
        assert_eq!(gate(&root), Ok(()));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_freshly_built_program_without_a_committed_blob_fails_the_gate() {
        let root = temp_tree("gate-uninstalled");
        matched_tree(&root);
        write(
            &root,
            "target/x86_64-unknown-none/release/schedtask",
            b"\x7fELF-SCHEDTASK-V1-BINARY",
        );

        let err = gate(&root).unwrap_err();
        assert!(err.contains("schedtask"), "unhelpful: {err}");
        assert!(err.contains("not installed"), "unhelpful: {err}");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn missing_fresh_output_is_unverified_and_fails_the_gate() {
        let root = temp_tree("gate-unverified");
        matched_tree(&root);
        fs::remove_dir_all(root.join("target")).ok();

        let relations =
            compare_embedded_vs_release(&root.join(EMBEDDED_REL), &paths(&root).user_release())
                .unwrap();
        assert!(relations
            .iter()
            .any(|r| matches!(r, BlobRelation::Unverified { name } if name == "hello")));
        let err = gate(&root).unwrap_err();
        assert!(err.contains("could not be verified"), "unhelpful: {err}");
        assert!(err.contains("kernel/embedded/hello"), "unhelpful: {err}");
        fs::remove_dir_all(&root).ok();
    }

    /// Cargo drops `.d` dep-info files and `.rlib` archives into the release
    /// directory next to the programs. They are not programs the kernel
    /// embeds, so they must never make a build look uninstalled.
    #[test]
    fn non_elf_release_outputs_do_not_look_uninstalled() {
        let root = temp_tree("gate-noelf");
        matched_tree(&root);
        write(
            &root,
            "target/x86_64-unknown-none/release/hello.d",
            b"hello: user/src/hello.rs\n",
        );
        write(
            &root,
            "target/x86_64-unknown-none/release/libschedtask.rlib",
            b"!<arch>\npadding-data",
        );
        assert_eq!(gate(&root), Ok(()));
        fs::remove_dir_all(&root).ok();
    }

    /// ELF detection is by magic bytes plus a readable header, not by
    /// extension or existence.
    #[test]
    fn elf_detection_uses_the_magic_bytes() {
        let root = temp_tree("elfmagic");
        write(
            &root,
            "program",
            &[0x7f, b'E', b'L', b'F', 2, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        );
        write(&root, "not-program", b"#!/bin/sh\necho hi\n");
        write(&root, "short", b"\x7fELF");
        assert!(is_elf_file(&root.join("program")));
        assert!(!is_elf_file(&root.join("not-program")));
        assert!(!is_elf_file(&root.join("short")));
        assert!(!is_elf_file(&root.join("missing")));
        fs::remove_dir_all(&root).ok();
    }

    /// A byte string `is_elf_file` will accept: magic + full identification
    /// header (EI_NIDENT is 16 bytes), so a short program name still needs
    /// padding before it reads as a program.
    fn elf_blob(tag: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0x7f, b'E', b'L', b'F', 2, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        bytes.extend_from_slice(tag);
        bytes
    }

    /// The freshness gate's build set is the embedded tree, so no committed
    /// program can be absent from it. Written the other way -- a gate listing
    /// the crates it happens to care about -- 22 of the 23 blobs would have
    /// been `Unverified` rather than checked, and the gate would still pass.
    #[test]
    fn freshness_build_covers_every_embedded_program() {
        let root = temp_tree("fresh-set");
        for name in ["schedtask", "hello", "badcap"] {
            write(
                &root,
                &format!("kernel/embedded/{name}"),
                &elf_blob(name.as_bytes()),
            );
        }
        // A stray non-ELF file is not a program, so it must not reach cargo as
        // `-p` and fail the build for a reason unrelated to userspace.
        write(&root, "kernel/embedded/README.md", b"# blobs\n");

        assert_eq!(
            userspace_build_packages(&root.join(EMBEDDED_REL)).unwrap(),
            vec![
                "badcap".to_string(),
                "hello".to_string(),
                "schedtask".to_string()
            ]
        );
        fs::remove_dir_all(&root).ok();
    }

    /// `imgfilter_sse2` is an ELF the kernel embeds, but it is the SSE2-target
    /// rebuild of package `imgfilter`, not its own crate. Passing that name to
    /// `cargo -p` on the soft-float target would fail the freshness build.
    #[test]
    fn sse2_blob_is_not_a_default_target_package() {
        let root = temp_tree("sse2-set");
        for name in ["hello", SSE2_EMBEDDED_NAME] {
            write(
                &root,
                &format!("kernel/embedded/{name}"),
                &elf_blob(name.as_bytes()),
            );
        }
        assert_eq!(
            userspace_build_packages(&root.join(EMBEDDED_REL)).unwrap(),
            vec!["hello".to_string()]
        );
        fs::remove_dir_all(&root).ok();
    }

    /// A swapped SSE2 blob must fail the gate on the recorded hash alone.
    /// No nightly toolchain and no fresh ELF are involved.
    #[test]
    fn sse2_blob_that_differs_from_the_recorded_hash_is_refused() {
        let root = temp_tree("sse2-hash");
        matched_tree(&root);
        write(
            &root,
            "kernel/embedded/imgfilter_sse2",
            &elf_blob(b"not-the-recorded-image"),
        );
        let err = gate(&root).unwrap_err();
        assert!(
            err.contains(SSE2_EMBEDDED_SHA256),
            "refusal must name the recorded hash: {err}"
        );
        assert!(
            err.contains("does not match the recorded hash"),
            "refusal must say the blob is untrusted: {err}"
        );
        fs::remove_dir_all(&root).ok();
    }

    /// Deleting the image in a tree that has the SSE2 target must fail here,
    /// not later as a raw `include_bytes!` error. A fixture with no target
    /// spec is not this blob and still passes.
    #[test]
    fn missing_sse2_blob_is_refused_when_the_target_spec_exists() {
        let root = temp_tree("sse2-missing");
        matched_tree(&root);
        write(&root, SSE2_TARGET_REL, b"{}\n");
        let err = gate(&root).unwrap_err();
        assert!(
            err.contains("imgfilter_sse2") && err.contains("is missing"),
            "refusal must name the missing image: {err}"
        );
        fs::remove_dir_all(&root).ok();
    }

    /// The image this branch embeds is the one the gate will accept.
    #[test]
    fn checked_in_sse2_blob_matches_the_recorded_hash() {
        let path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../kernel/embedded/imgfilter_sse2");
        let sha = sha256_file(&path).expect("checked-in imgfilter_sse2");
        assert_eq!(sha, SSE2_EMBEDDED_SHA256);
    }

    /// Refusing beats building nothing: an absent or empty embedded tree would
    /// otherwise leave the gate comparing two empty directories and reporting
    /// no drift.
    #[test]
    fn an_empty_embedded_tree_refuses_the_freshness_build() {
        let root = temp_tree("fresh-empty");
        fs::create_dir_all(&root).expect("mkdir");
        let err = userspace_build_packages(&root.join(EMBEDDED_REL)).unwrap_err();
        assert!(
            err.contains("no embedded ELF programs"),
            "refusal says nothing about why: {err}"
        );
        // Same for a tree that holds files but none of them are programs.
        write(&root, "kernel/embedded/README.md", b"# blobs\n");
        assert!(userspace_build_packages(&root.join(EMBEDDED_REL)).is_err());
        fs::remove_dir_all(&root).ok();
    }

    // ------------------------------------------------- boot-image provenance

    #[test]
    fn provenance_record_round_trips_and_verifies_the_disk() {
        let root = temp_tree("record");
        matched_tree(&root);
        write(&root, "kernel/src/main.rs", b"fn main() {}\n");
        let efi = b"UEFI-KERNEL-V1";
        let paths = paths(&root);
        fs::create_dir_all(paths.kernel_efi().parent().unwrap()).expect("mkdir");
        fs::write(paths.kernel_efi(), efi).expect("write EFI");
        write_fat_disk(&paths.disk_image, efi);
        let disk_before = sha256_file(&paths.disk_image).unwrap();
        assert_eq!(
            packed_efi_sha256(&paths.disk_image).unwrap(),
            sha256_hex(efi)
        );
        assert_eq!(sha256_file(&paths.disk_image).unwrap(), disk_before);

        let sidecar = record(&root).unwrap();
        let text = fs::read_to_string(&sidecar).unwrap();
        assert!(text.contains("disk_image_sha256="));
        assert!(text.contains(&format!("kernel_efi_sha256={}", sha256_hex(efi))));
        assert!(text.contains("embedded_hello="));
        assert!(text.contains("source_digest="));
        assert!(text.contains("kernel_route="));
        assert!(text.contains("git_branch="));
        assert!(text.contains("rustc="));

        // The image that was recorded verifies cleanly...
        assert!(verify_boot_disk(&paths.disk_image, &sidecar).is_ok());

        // ... and a tampered image is refused with both hashes named.
        let forged = temp_tree("forged");
        fs::copy(&paths.disk_image, forged.join("disk.img")).ok();
        // Bump one byte inside the forged copy.
        let mut bytes = fs::read(forged.join("disk.img")).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0x01;
        fs::write(forged.join("disk.img"), &bytes).unwrap();
        let err = verify_boot_disk(&forged.join("disk.img"), &sidecar).unwrap_err();
        assert!(err.contains("does not match"), "unhelpful: {err}");
        assert!(
            err.contains("disk_image_sha256=") || err.contains("recorded"),
            "unhelpful: {err}"
        );

        fs::remove_dir_all(&root).ok();
        fs::remove_dir_all(&forged).ok();
    }

    #[test]
    fn provenance_refuses_a_disk_packed_with_a_stale_efi() {
        let root = temp_tree("record-stale-efi");
        matched_tree(&root);
        let paths = paths(&root);
        fs::create_dir_all(paths.kernel_efi().parent().unwrap()).expect("mkdir");
        fs::write(paths.kernel_efi(), b"UEFI-KERNEL-V2-FRESH").expect("write fresh EFI");
        write_fat_disk(&paths.disk_image, b"UEFI-KERNEL-V1-STALE");

        let err = record(&root).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("packed kernel EFI"), "{err}");
        assert!(err.to_string().contains("fresh build"), "{err}");
        assert!(err
            .to_string()
            .contains(&sha256_hex(b"UEFI-KERNEL-V1-STALE")));
        assert!(err
            .to_string()
            .contains(&sha256_hex(b"UEFI-KERNEL-V2-FRESH")));
        assert!(!paths.disk_provenance.exists());
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn provenance_writes_only_to_the_selected_target() {
        let root = temp_tree("record-alt-target");
        matched_tree(&root);
        let alternate = ArtifactPaths::from_env_value(&root, Some(OsStr::new("target-alt")));
        write(
            &root,
            "target-alt/x86_64-unknown-none/release/hello",
            b"ELF-HELLO-V1",
        );
        write(
            &root,
            "target-alt/x86_64-unknown-none/release/primes",
            b"ELF-PRIMES-V1",
        );
        fs::create_dir_all(alternate.kernel_efi().parent().unwrap()).expect("mkdir");
        fs::write(alternate.kernel_efi(), b"UEFI-ALT-TARGET").expect("write EFI");
        write_fat_disk(&alternate.disk_image, b"UEFI-ALT-TARGET");

        let sidecar = record_build_provenance_at(&root, &alternate, KERNEL_ROUTE_DEFAULT).unwrap();
        assert_eq!(sidecar, alternate.disk_provenance);
        assert!(sidecar.is_file());
        assert!(!root.join("target/disk.img.provenance").exists());
        let text = fs::read_to_string(sidecar).unwrap();
        assert!(text.contains(&format!(
            "kernel_efi_sha256={}",
            sha256_hex(b"UEFI-ALT-TARGET")
        )));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn verify_boot_disk_refuses_a_missing_or_empty_record() {
        let root = temp_tree("record-missing");
        matched_tree(&root);
        write(&root, "target/disk.img", b"DISK");

        // A missing sidecar is a hard error, not a silent pass.
        let err = verify_boot_disk(
            &root.join("target/disk.img"),
            &root.join("target/disk.img.provenance"),
        )
        .unwrap_err();
        assert!(err.contains("not found"), "unhelpful: {err}");
        assert!(err.contains("cargo xtask build"), "unhelpful: {err}");

        // A sidecar without a disk_image_sha256 line is equally refused.
        write(
            &root,
            "target/disk.img.provenance",
            b"kernel_efi_sha256=abc\ngit_branch=x\n",
        );
        let err = verify_boot_disk(
            &root.join("target/disk.img"),
            &root.join("target/disk.img.provenance"),
        )
        .unwrap_err();
        assert!(err.contains("disk_image_sha256"), "unhelpful: {err}");

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn verify_boot_disk_refuses_a_missing_disk() {
        let root = temp_tree("record-disk-missing");
        let err = verify_boot_disk(
            &root.join("target/disk.img"),
            &root.join("target/disk.img.provenance"),
        )
        .unwrap_err();
        assert!(err.contains("does not exist"), "unhelpful: {err}");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn parse_build_provenance_skips_malformed_lines() {
        let map = parse_build_provenance("a=b\nnoequals\nc=d\ngit_dirty=1\n");
        assert_eq!(map.get("a").map(String::as_str), Some("b"));
        assert_eq!(map.get("c").map(String::as_str), Some("d"));
        assert_eq!(map.get("git_dirty").map(String::as_str), Some("1"));
        assert_eq!(map.len(), 3);
    }

    // ------------------------------------------------------ source identity

    /// A `git` helper for the identity tests: run `git <args>` in `cwd`.
    fn git(cwd: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Turn `root` into a one-commit git repository and return its HEAD, so the
    /// `git_commit` half of the identity gate has a real current commit to
    /// compare against.
    fn commit_tree(root: &Path) -> String {
        git(root, &["init", "-q"]);
        git(root, &["config", "user.email", "t@t"]);
        git(root, &["config", "user.name", "t"]);
        git(root, &["config", "commit.gpgsign", "false"]);
        git(root, &["add", "-A"]);
        git(root, &["commit", "-q", "-m", "c1"]);
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["rev-parse", "HEAD"])
            .output()
            .expect("rev-parse");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn source_digest_covers_storage_and_drivers_build_inputs() {
        // The kernel path-depends on these crates; a change there must change
        // the source identity of any previously built artifact.
        let root = temp_tree("digest-storage");
        matched_tree(&root);
        write(&root, "storage/vfs/src/lib.rs", b"pub fn v1() {}\n");
        let before = source_digest(&root).unwrap();
        write(&root, "storage/vfs/src/lib.rs", b"pub fn v2() {}\n");
        let after = source_digest(&root).unwrap();
        assert_ne!(
            before, after,
            "storage/ change must invalidate source identity"
        );
        write(
            &root,
            "drivers/virtio-block/src/lib.rs",
            b"pub fn d1() {}\n",
        );
        let drivers_digest = source_digest(&root).unwrap();
        assert_ne!(
            after, drivers_digest,
            "drivers/ change must invalidate identity"
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn kernel_route_of_resolves_every_accepted_spelling() {
        // The four spellings scripts/build.sh accepts, and the one name each
        // resolves to.
        for raw in [None, Some(""), Some("0")] {
            assert_eq!(
                kernel_route_of(raw),
                Ok(KERNEL_ROUTE_DEFAULT),
                "unset/empty/0 must mean the kernel with no feature added: {raw:?}"
            );
        }
        assert_eq!(
            kernel_route_of(Some("1")),
            Ok(KERNEL_ROUTE_KBD_TELEMETRY),
            "1 must mean the recorder kernel"
        );
        // Anything else is refused rather than folded into the default route,
        // which is what let `KBD_TELEMETRY=true` build a silent default kernel.
        for raw in [Some("true"), Some("yes"), Some("2"), Some(" 1"), Some("01")] {
            let err = kernel_route_of(raw)
                .err()
                .unwrap_or_else(|| panic!("{raw:?} must be refused, not guessed"));
            assert!(
                err.contains(KERNEL_ROUTE_ENV) && err.contains("scripts/build.sh"),
                "unhelpful: {err}"
            );
        }
    }

    #[test]
    fn verify_source_identity_accepts_a_current_records_sidecar() {
        let root = temp_tree("identity-ok");
        matched_tree(&root);
        write(
            &root,
            "target/disk.img.provenance",
            format!(
                "source_digest={}\nkernel_route={KERNEL_ROUTE_DEFAULT}\n",
                source_digest(&root).unwrap()
            )
            .as_bytes(),
        );
        assert_eq!(
            verify_source_identity_at(
                &root,
                &root.join("target/disk.img.provenance"),
                KERNEL_ROUTE_DEFAULT
            ),
            Ok(())
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn verify_source_identity_refuses_the_other_build_route() {
        // Both routes are buildable from one commit with one `source_digest`,
        // so the digest and the commit above cannot tell them apart; this is
        // the half that can.
        let root = temp_tree("identity-route");
        matched_tree(&root);
        write(
            &root,
            "target/disk.img.provenance",
            format!(
                "source_digest={}\nkernel_route={KERNEL_ROUTE_DEFAULT}\n",
                source_digest(&root).unwrap()
            )
            .as_bytes(),
        );
        let sidecar = root.join("target/disk.img.provenance");
        assert_eq!(
            verify_source_identity_at(&root, &sidecar, KERNEL_ROUTE_DEFAULT),
            Ok(())
        );
        let err =
            verify_source_identity_at(&root, &sidecar, KERNEL_ROUTE_KBD_TELEMETRY).unwrap_err();
        assert!(err.contains("build route mismatch"), "unhelpful: {err}");
        assert!(
            err.contains(&format!("kernel_route={KERNEL_ROUTE_DEFAULT}")),
            "must name what was recorded: {err}"
        );
        assert!(
            err.contains(KERNEL_ROUTE_KBD_TELEMETRY),
            "must name what was asked for: {err}"
        );
        assert!(err.contains("cargo xtask build"), "unhelpful: {err}");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn verify_source_identity_refuses_a_record_that_names_no_route() {
        // A sidecar without the field was minted when neither route was
        // recorded, so absence cannot be read as `default`. The same tree with
        // the line present is accepted two rows below, so this is the line
        // being refused and not the digest.
        let root = temp_tree("identity-route-absent");
        matched_tree(&root);
        let digest = source_digest(&root).unwrap();
        let sidecar = root.join("target/disk.img.provenance");
        write(
            &root,
            "target/disk.img.provenance",
            format!("source_digest={digest}\n").as_bytes(),
        );
        let err = verify_source_identity_at(&root, &sidecar, KERNEL_ROUTE_DEFAULT).unwrap_err();
        assert!(err.contains("no kernel_route"), "unhelpful: {err}");
        assert!(err.contains("cargo xtask build"), "unhelpful: {err}");

        write(
            &root,
            "target/disk.img.provenance",
            format!("source_digest={digest}\nkernel_route={KERNEL_ROUTE_DEFAULT}\n").as_bytes(),
        );
        assert_eq!(
            verify_source_identity_at(&root, &sidecar, KERNEL_ROUTE_DEFAULT),
            Ok(())
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn verify_source_identity_refuses_source_changed_since_build() {
        let root = temp_tree("identity-stale");
        matched_tree(&root);
        write(
            &root,
            "target/disk.img.provenance",
            format!(
                "source_digest={}\nkernel_route={KERNEL_ROUTE_DEFAULT}\n",
                source_digest(&root).unwrap()
            )
            .as_bytes(),
        );
        // The forbidden case: a build input changes after the artifact was
        // produced. The old artifact must not be treated as the new source.
        write(&root, "user/src/hello.rs", b"fn main() { println!(); }\n");
        let err = verify_source_identity_at(
            &root,
            &root.join("target/disk.img.provenance"),
            KERNEL_ROUTE_DEFAULT,
        )
        .unwrap_err();
        assert!(err.contains("source changed"), "unhelpful: {err}");
        assert!(err.contains("cargo xtask build"), "unhelpful: {err}");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn verify_source_identity_refuses_a_moved_ref_between_build_and_launch() {
        let root = temp_tree("identity-ref-moved");
        matched_tree(&root);
        let head = commit_tree(&root);
        // The artifact was built when HEAD was a different commit: a ref moved
        // between build and launch, which must not relabel the old artifact as
        // the new source.
        let forged_commit = "0".repeat(40);
        assert_ne!(head, forged_commit);
        write(
            &root,
            "target/disk.img.provenance",
            format!(
                "source_digest={}\nkernel_route={KERNEL_ROUTE_DEFAULT}\ngit_commit={}\ngit_branch=refs/heads/x\n",
                source_digest(&root).unwrap(),
                forged_commit
            )
            .as_bytes(),
        );
        let err = verify_source_identity_at(
            &root,
            &root.join("target/disk.img.provenance"),
            KERNEL_ROUTE_DEFAULT,
        )
        .unwrap_err();
        assert!(
            err.contains("ref moved between build and launch"),
            "unhelpful: {err}"
        );
        assert!(err.contains("relabel"), "unhelpful: {err}");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn verify_source_identity_accepts_the_current_commit_even_when_dirty() {
        // Only the commit pins the source; local edits that do not touch build
        // inputs (docs, ledger, harness) keep the identity valid, matching how
        // a non-source checkout is still the same source.
        let root = temp_tree("identity-dirty-ok");
        matched_tree(&root);
        let head = commit_tree(&root);
        write(
            &root,
            "target/disk.img.provenance",
            format!(
                "source_digest={}\nkernel_route={KERNEL_ROUTE_DEFAULT}\ngit_commit={}\n",
                source_digest(&root).unwrap(),
                head
            )
            .as_bytes(),
        );
        write(&root, "docs/ledger.md", b"notes\n");
        assert_eq!(
            verify_source_identity_at(
                &root,
                &root.join("target/disk.img.provenance"),
                KERNEL_ROUTE_DEFAULT
            ),
            Ok(())
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn verify_source_identity_refuses_a_missing_record() {
        let root = temp_tree("identity-missing");
        matched_tree(&root);
        let err = verify_source_identity_at(
            &root,
            &root.join("target/disk.img.provenance"),
            KERNEL_ROUTE_DEFAULT,
        )
        .unwrap_err();
        assert!(err.contains("not found"), "unhelpful: {err}");
        fs::remove_dir_all(&root).ok();
    }
}
