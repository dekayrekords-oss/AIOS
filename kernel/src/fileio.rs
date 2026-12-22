//! Minimal read-only userspace file access (Checkpoint 4).
//!
//! See `docs/USERFILE_READONLY_DESIGN.md` for the full design and rationale.
//! In short: this module keeps the exact `aios_vfs::MountTable` that
//! `storage::fsprobe::gate` already validated (fixture marker, RO-refusal-
//! spends-no-DMA-frame, root listing) alive for the kernel's lifetime,
//! instead of dropping it at the end of that boot-time diagnostic, and adds
//! a small, fixed-size, system-wide table of currently-open files that
//! `SYS_FILE_OPEN`/`SYS_FILE_READ`/`SYS_HANDLE_CLOSE` operate on through the
//! existing per-process capability-handle machinery in `ipc`/`proc` --
//! nothing here bypasses `resolve_handle`'s rights/kind/generation checks.
//!
//! Authorization is entirely `proc::resolve_handle`'s job (the same
//! generation-checked, per-process, kind-checked lookup every IPC syscall
//! already uses) -- this module's own table has no separate owner field.
//! That is deliberate: it is what lets a file be granted to a process at
//! spawn time exactly like a port can be (see
//! `docs/USERFILE_READONLY_DESIGN.md`'s note on reusing `HandleGrant` for
//! cross-process adversarial tests), without a second, redundant ownership
//! check that would have to special-cased the grant path.

use crate::lock_src::KernelLock;
use crate::sync_diag::DiagSpinLock;
use aios_vfs::{CloseRoute, MountReservation, MountTable, OpenFlags, Path, SeekFrom, Stat, VfsError};

/// Fixed, small, system-wide cap on simultaneously open files. Deliberately
/// small so quota exhaustion is a real, reachable, testable condition.
pub const MAX_OPEN_FILES: usize = 32;

/// Longest remembered path, matching the syscall layer's path-length cap.
/// Reads/writes still resolve this path; close uses the retained filesystem
/// identity so teardown does not rebuild paths or allocate candidate lists.
const MAX_STORED_PATH: usize = 255;

/// An open handle and the identity of its minting filesystem. The identity
/// remains distinct after mount replacement; close then refuses honestly.
#[derive(Clone)]
struct OpenEntry {
    vfs_handle: aios_vfs::Handle,
    close_route: CloseRoute,
    path_buf: [u8; MAX_STORED_PATH],
    path_len: u8,
}

fn stored_path(entry: &OpenEntry) -> Result<Path, VfsError> {
    let bytes = &entry.path_buf[..entry.path_len as usize];
    let s = core::str::from_utf8(bytes).map_err(|_| VfsError::InvalidPath)?;
    Path::parse(s)
}

/// Existing guest-only fault hook: skip the backend close and report an
/// unconfirmed flush. Kept under its established name for the checkpoint
/// tests; close no longer resolves a path or probes filesystem metadata.
static POISON_RESOLVE_ON_CLOSE: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Guest-test-only: force the next close to report an unconfirmed flush
/// without calling the backend. Never call this outside `ipctest.rs`.
pub fn inject_resolve_failure_on_next_close(on: bool) {
    POISON_RESOLVE_ON_CLOSE.store(on, core::sync::atomic::Ordering::SeqCst);
}

// ── Path-scoped fault injection for the journal protocol tests ──────────────
//
// Guest-test-only. Like `inject_resolve_failure_on_next_close` above, these are
// plain kernel state that **no syscall reads or writes**: only
// `kernel/src/ipctest.rs` calls the setters. They exist because the first
// journal batch could only *source-review* the short-write, unconfirmed-close
// and read-error paths (see `docs/WORKBUDDY_JOURNAL_RECOVERY_20260924.md` §6.1),
// and a path that is only reviewed is not a path that is known to work.
//
// **Why this layer.** `SYS_FILE_WRITE`/`SYS_FILE_READ` hand `fileio::write`/
// `read`'s `Ok(n)` straight back to userspace and collapse `Err` to `u64::MAX`
// (which `userlib` turns into `None`); `SYS_HANDLE_CLOSE` returns `close`'s
// `bool` unchanged. Injecting here therefore changes **exactly the value the
// broker branches on**. Injecting deeper -- inside `aios_fatfs`, say -- would
// exercise a path the broker never observes directly.
//
// **Lock-free on purpose.** These are plain atomics rather than a
// `DiagSpinLock` because the checks run *while `FS` is already held*. Taking a
// second diagnostic lock there reports a `[LOCK:ORDER]` violation on **every**
// file operation (`acquiring=fs.faults held=fs.files`) and floods the serial
// log. A fault plan that has to be nested inside another lock to work is the
// wrong shape; atomics need no ordering with `FS` at all.
//
// **Scoping.** Every fault names the one path it applies to. Matching is on a
// 64-bit FNV-1a fingerprint of the path plus its length -- storing the path
// itself would need the lock this deliberately avoids. A collision would need
// another path of the same length with the same 64-bit digest; the worst case
// is that a test faults the wrong file, which its own medium assertions then
// catch.
//
// **Lifetime.** Read and close faults are one-shot. The write fault is a
// bounded byte *budget*, because a single one-shot short write would not reach
// the broker's `ShortWrite` branch at all: `journal_write` loops until all 40
// bytes are accepted, so it would simply retry and succeed. The budget can
// express "refuse outright" (`0`) and "accept exactly n bytes, then refuse the
// rest" (`0 < n < len`), which is what leaves a genuinely truncated record on
// the medium. `clear_injections` resets everything and is called from the
// tests' own cleanup, so a case that fails part-way cannot leak a fault into a
// later case.
//
// Added 2026-09-25 by the workbuddy journal lane; the storage owner should
// review this hunk before integration.

/// `INJECT_LEN` value meaning "no fault armed".
const FAULT_DISARMED: usize = 0;
/// `INJECT_WRITE_BUDGET` value meaning "no write fault armed".
const NO_WRITE_BUDGET: usize = usize::MAX;

/// Length of the path the armed faults are scoped to. Zero = disarmed. This is
/// the word that makes a plan visible, so it is published last and cleared
/// first.
static INJECT_LEN: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(FAULT_DISARMED);
/// 64-bit FNV-1a fingerprint of that path.
static INJECT_HASH: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Bytes the next matching writes may accept in total.
static INJECT_WRITE_BUDGET: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(NO_WRITE_BUDGET);
/// One-shot: refuse the next matching read.
static INJECT_READ_FAIL: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
/// One-shot: report the next matching close as unconfirmed, **without running
/// the flush**. See `inject_close_failure`.
static INJECT_CLOSE_FAIL: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
/// One-shot: refuse the next matching **read-open** (`open_for_read`).
///
/// This exists because "the reopen was refused" and "the read-back disagreed"
/// are different facts, and the disk-full probe must be able to tell them
/// apart: no read is performed when the open fails, so no content comparison
/// happened and none may be reported. `INJECT_READ_FAIL` cannot model this --
/// it fails a read that was actually issued. See `inject_open_failure`.
static INJECT_OPEN_FAIL: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
/// Matching closes to let through before `INJECT_CLOSE_FAIL` fires.
///
/// The one-shot form can only reach the *first* close of a path, and the
/// broker closes `AGENT.JRN` twice per `Set` — once for the prepare and once
/// for the finalize. Reaching the second one is the whole point of the
/// finalize-barrier regression, so the plan needs a way to skip past the
/// first. `0` reproduces the original one-shot semantics exactly.
static INJECT_CLOSE_SKIP: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// 64-bit FNV-1a over a path.
fn path_fingerprint(path: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in path {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Point the plan at `path`, discarding any previously armed fault.
fn faults_arm(path: &[u8]) {
    use core::sync::atomic::Ordering;
    // Clear first, so a concurrent reader can never see a half-set plan.
    INJECT_LEN.store(FAULT_DISARMED, Ordering::Release);
    INJECT_HASH.store(path_fingerprint(path), Ordering::Relaxed);
    INJECT_WRITE_BUDGET.store(NO_WRITE_BUDGET, Ordering::Relaxed);
    INJECT_READ_FAIL.store(false, Ordering::Relaxed);
    INJECT_CLOSE_FAIL.store(false, Ordering::Relaxed);
    INJECT_OPEN_FAIL.store(false, Ordering::Relaxed);
    // Publish last.
    INJECT_LEN.store(path.len(), Ordering::Release);
}

/// Whether `path` is the path the plan is scoped to.
fn fault_targets(path: &[u8]) -> bool {
    use core::sync::atomic::Ordering;
    let len = INJECT_LEN.load(Ordering::Acquire);
    len != FAULT_DISARMED
        && len == path.len()
        && INJECT_HASH.load(Ordering::Relaxed) == path_fingerprint(path)
}

/// Guest-test-only: the next matching writes may accept `accept` bytes in
/// total, after which matching writes are refused. `accept == 0` refuses the
/// next matching write outright. Never call this outside `ipctest.rs`.
pub fn inject_write_budget(path: &[u8], accept: usize) {
    faults_arm(path);
    INJECT_WRITE_BUDGET.store(accept, core::sync::atomic::Ordering::Relaxed);
}

/// Guest-test-only: the next matching read fails, the way a real device read
/// error would. This models "the bytes could not be read" and never "the file
/// is absent" -- those are different facts and the tests must not conflate
/// them. Never call this outside `ipctest.rs`.
pub fn inject_read_failure(path: &[u8]) {
    faults_arm(path);
    INJECT_READ_FAIL.store(true, core::sync::atomic::Ordering::Relaxed);
}

/// Guest-test-only: the next matching **read-open** is refused with
/// [`VfsError::Io`], as though the path could not be opened.
///
/// Deliberately **not** [`VfsError::NotFound`]: "the path is absent" and "the
/// open could not be completed" are different facts, and a caller that needs
/// to distinguish them must not be handed a lie by its own fault hook. No read
/// is issued, so a caller must not report a content comparison on the strength
/// of this fault -- it models an *uncertified* result, never corruption. Never
/// call this outside `ipctest.rs`.
pub fn inject_open_failure(path: &[u8]) {
    faults_arm(path);
    INJECT_OPEN_FAIL.store(true, core::sync::atomic::Ordering::Relaxed);
}

/// Guest-test-only: the next matching close reports an unconfirmed flush and
/// **skips the flush entirely** -- the same thing
/// `inject_resolve_failure_on_next_close` models for the kernel-side
/// backend close.
///
/// This does **not** model media loss. Every byte written before it is already
/// device-acknowledged; what changes is whether the flush ran and what was
/// reported. A test built on this hook may claim "the broker refused an
/// unconfirmed flush", never "the data was lost". Never call this outside
/// `ipctest.rs`.
pub fn inject_close_failure(path: &[u8]) {
    faults_arm(path);
    INJECT_CLOSE_SKIP.store(0, core::sync::atomic::Ordering::Relaxed);
    INJECT_CLOSE_FAIL.store(true, core::sync::atomic::Ordering::Relaxed);
}

/// Guest-test-only: the same fault as [`inject_close_failure`], but the next
/// `skip` matching closes succeed normally and the one after that is reported
/// unconfirmed.
///
/// This exists for the **finalize** barrier. `journal_write` is called twice
/// per `Set` and both calls close the same path, so a one-shot fault always
/// lands on the prepare; the finalize — the call whose failure is supposed to
/// withhold the `Done` — is unreachable without a way to step past the first.
/// `skip = 1` is the finalize. Never call this outside `ipctest.rs`.
pub fn inject_close_failure_after(path: &[u8], skip: usize) {
    faults_arm(path);
    INJECT_CLOSE_SKIP.store(skip, core::sync::atomic::Ordering::Relaxed);
    INJECT_CLOSE_FAIL.store(true, core::sync::atomic::Ordering::Relaxed);
}

/// Disarm every fault. Called from the journal tests' cleanup so a failing case
/// cannot leave an injection armed for an unrelated later case.
pub fn clear_injections() {
    use core::sync::atomic::Ordering;
    INJECT_LEN.store(FAULT_DISARMED, Ordering::Release);
    INJECT_WRITE_BUDGET.store(NO_WRITE_BUDGET, Ordering::Relaxed);
    INJECT_READ_FAIL.store(false, Ordering::Relaxed);
    INJECT_CLOSE_FAIL.store(false, Ordering::Relaxed);
    INJECT_CLOSE_SKIP.store(0, Ordering::Relaxed);
    INJECT_OPEN_FAIL.store(false, Ordering::Relaxed);
}

/// Consume the write fault for `path`, if one is armed. `Some(n)` means the
/// caller must accept only `n` bytes (`0` = refuse the write); `None` means the
/// write should proceed normally.
fn fault_take_write(path: &[u8], want: usize) -> Option<usize> {
    use core::sync::atomic::Ordering;
    if !fault_targets(path) {
        return None;
    }
    let budget = INJECT_WRITE_BUDGET.load(Ordering::Relaxed);
    if budget == NO_WRITE_BUDGET {
        return None;
    }
    if budget >= want {
        // Not binding: let the whole write through, and bill the budget.
        INJECT_WRITE_BUDGET.store(budget - want, Ordering::Relaxed);
        return None;
    }
    // Binding: accept this much, then refuse everything after it.
    INJECT_WRITE_BUDGET.store(0, Ordering::Relaxed);
    Some(budget)
}

/// Consume the read fault for `path`, if one is armed.
fn fault_take_read(path: &[u8]) -> bool {
    fault_targets(path) && INJECT_READ_FAIL.swap(false, core::sync::atomic::Ordering::Relaxed)
}

/// Consume the read-open fault for `path`, if one is armed.
fn fault_take_open(path: &[u8]) -> bool {
    fault_targets(path) && INJECT_OPEN_FAIL.swap(false, core::sync::atomic::Ordering::Relaxed)
}

/// Consume the close fault for `path`, if one is armed.
fn fault_take_close(path: &[u8]) -> bool {
    use core::sync::atomic::Ordering;
    if !fault_targets(path) || !INJECT_CLOSE_FAIL.load(Ordering::Relaxed) {
        return false;
    }
    // Step past the closes the caller asked to let through. Only *matching*
    // closes are counted, so skipping does not depend on how many unrelated
    // files happen to be closed in between.
    let skip = INJECT_CLOSE_SKIP.load(Ordering::Relaxed);
    if skip > 0 {
        INJECT_CLOSE_SKIP.store(skip - 1, Ordering::Relaxed);
        return false;
    }
    INJECT_CLOSE_FAIL.store(false, Ordering::Relaxed);
    true
}

/// MMIO windows every storage device this checkpoint touches from syscall
/// context uses (four capability regions each), recorded by
/// `storage::fsprobe::gate`/`mount_writable` as each device is discovered.
/// The kernel never reloads CR3 on a syscall or interrupt (see
/// `proc::map_interrupt_mmio`'s doc comment for the identical APIC-window
/// problem), and `AddressSpace::new_user` only mirrors the identity range
/// `0..mem_top` -- PCI BARs sit above it. Without mapping these into every
/// process the same way the APIC windows already are, the very first real
/// disk access made from inside a syscall (as opposed to from boot_tail's
/// own address space) faults on whichever process happens to be current.
///
/// Sized for two devices (the read-only fixture and the writable one) --
/// **`record_mmio_windows` appends into the first free 4-slot group; it
/// does not overwrite an earlier device's windows.** The read-only
/// checkpoint's original version of this static only ever held one
/// device's regions and used plain assignment, which would have silently
/// discarded the read-only fixture's own mapping the moment a second
/// device (the writable fixture) also called it -- fixed here before ever
/// exercising two such devices in the same run, not after finding the
/// resulting page fault the hard way a second time.
const MMIO_DEVICE_SLOTS: usize = 2;
const MMIO_REGIONS_PER_DEVICE: usize = 4;
static STORAGE_MMIO: DiagSpinLock<
    [Option<(u64, u32)>; MMIO_DEVICE_SLOTS * MMIO_REGIONS_PER_DEVICE],
    KernelLock,
> = DiagSpinLock::new_named(
    "fs.mmio_windows",
    [None; MMIO_DEVICE_SLOTS * MMIO_REGIONS_PER_DEVICE],
);

/// Record one device's four MMIO capability regions for `proc::spawn`/
/// `spawn_with_grants` to map into every subsequently created process.
/// Called once per device, from `fsprobe::gate`/`fsprobe::mount_writable`,
/// before any read/handoff to userspace. A no-op (silently drops the
/// windows, logged nowhere) if more than `MMIO_DEVICE_SLOTS` devices ever
/// call this -- not reachable with today's two fixture devices, but a
/// bounds check rather than a panic if that ever changes.
pub fn record_mmio_windows(regions: &[(u64, u32); MMIO_REGIONS_PER_DEVICE]) {
    let mut s = STORAGE_MMIO.lock();
    if let Some(free) = s
        .chunks_exact(MMIO_REGIONS_PER_DEVICE)
        .position(|chunk| chunk.iter().all(|w| w.is_none()))
    {
        let base = free * MMIO_REGIONS_PER_DEVICE;
        for (i, w) in regions.iter().enumerate() {
            s[base + i] = Some(*w);
        }
    }
}

/// Every recorded window across every device, for `proc`'s spawn-time
/// mapping step.
pub fn mmio_windows() -> [Option<(u64, u32)>; MMIO_DEVICE_SLOTS * MMIO_REGIONS_PER_DEVICE] {
    *STORAGE_MMIO.lock()
}

struct FileState {
    mount: Option<MountTable>,
    mount_leased: bool,
    open: [Option<OpenEntry>; MAX_OPEN_FILES],
}

impl FileState {
    fn mount_mut(&mut self) -> Result<&mut MountTable, VfsError> {
        if self.mount_leased { return Err(VfsError::Busy); }
        self.mount.as_mut().ok_or(VfsError::NotFound)
    }
}

static FS: DiagSpinLock<FileState, KernelLock> = DiagSpinLock::new_named(
    "fs.files",
    FileState {
        mount: None,
        mount_leased: false,
        open: [const { None }; MAX_OPEN_FILES],
    },
);

/// Install the persistent mount. Called exactly once, only after
/// `fsprobe::gate`'s own read-only proof has fully passed -- the same
/// `MountTable` instance that proof already exercised, not a fresh mount.
pub fn install_mount(mount: MountTable) -> Result<(), VfsError> {
    let mut s = FS.lock();
    if s.mount_leased { return Err(VfsError::Busy); }
    s.mount = Some(mount);
    Ok(())
}

/// Whether the primary `/data` mount is the STORAGE-2 tiered filesystem
/// (RAM tier over exFAT) rather than a raw volume. Set by
/// `storage::fsprobe` when it installs an exFAT mount wrapped in
/// `aios_exfat::TieredFs`; guest tests use it to decide whether a
/// cold-vs-warm RAM-tier check applies.
static DATA_MOUNT_TIERED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

pub fn set_data_mount_tiered(v: bool) {
    DATA_MOUNT_TIERED.store(v, core::sync::atomic::Ordering::SeqCst);
}

pub fn data_mount_tiered() -> bool {
    DATA_MOUNT_TIERED.load(core::sync::atomic::Ordering::SeqCst)
}

/// Drop the RAM cache of the primary `/data` mount (a no-op when the mount
/// is not tiered). Used by the STORAGE-2 guest test to force a cold cache
/// regardless of what earlier tests already loaded.
pub fn flush_data_cache() -> Result<(), VfsError> {
    let mut s = FS.lock();
    let mount = s.mount_mut()?;
    let r = mount.resolve(&Path::parse("/data")?)?;
    r.fs.flush_cache()
}

fn open_common(path_bytes: &[u8], flags: OpenFlags) -> Result<u64, VfsError> {
    if path_bytes.len() > MAX_STORED_PATH {
        return Err(VfsError::InvalidPath);
    }
    let path_str = core::str::from_utf8(path_bytes).map_err(|_| VfsError::InvalidPath)?;
    let path = Path::parse(path_str)?;

    let mut s = FS.lock();
    let slot = s
        .open
        .iter()
        .position(|e| e.is_none())
        .ok_or(VfsError::Unsupported)?;

    let mount = s.mount_mut()?;
    let resolved = mount.resolve(&path)?;
    let vfs_handle = resolved.fs.open(&resolved.sub, flags)?;
    let close_route = resolved.close_route;

    let mut path_buf = [0u8; MAX_STORED_PATH];
    path_buf[..path_bytes.len()].copy_from_slice(path_bytes);
    s.open[slot] = Some(OpenEntry {
        vfs_handle,
        close_route,
        path_buf,
        path_len: path_bytes.len() as u8,
    });
    Ok(slot as u64)
}

/// Add a second (or further) mount point to the already-installed
/// persistent `MountTable` -- e.g. the writable fixture at `/wdata`
/// alongside the read-only fixture's own `/data`, mounted by
/// `storage::fsprobe::mount_writable`. Requires `install_mount` to have
/// already run (the read-only gate's own success is what creates the
/// table in the first place); a machine whose read-only gate never ran
/// has nothing to add a second mount to, which is a normal, not-a-failure
/// configuration for a profile that enables `virtio_fatfs_rw` without
/// `virtio_fatfs` (not a supported combination in practice, but not one
/// that should panic either).
pub fn add_mount(
    point: &str,
    fs: alloc::boxed::Box<dyn aios_vfs::FileSystem>,
) -> Result<(), &'static str> {
    let mut s = FS.lock();
    let mount = s.mount_mut().map_err(|error| match error {
        VfsError::Busy => "mount table is busy",
        _ => "no primary mount installed yet",
    })?;
    let p = Path::parse(point).map_err(|error| match error {
        VfsError::AllocationRefused => "mount path allocation was refused",
        _ => "invalid mount point",
    })?;
    mount.mount(&p, fs).map_err(|error| match error {
        VfsError::AllocationRefused => "mount allocation was refused",
        _ => "mount failed",
    })?;
    Ok(())
}

/// A boot-time constructor runs only after admission. Its own error is kept
/// separate from admission refusal so callers retain their existing diagnostics.
#[derive(Debug, PartialEq, Eq)]
pub enum AddMountError<E> {
    Admission(&'static str),
    Build(E),
}

// Move the table out under FS, then release FS before filesystem/device work.
// While leased, new opens/mount changes refuse Busy. An existing open file also
// refuses the lease, so close can never retire a handle with its table absent.
// This avoids holding fs.files across a re-attach that records fs.storage_mmio
// (both rank 0), and avoids a self-referential lock-guard/reservation pair.
struct PersistentMountLease {
    table: Option<MountTable>,
}

impl PersistentMountLease {
    fn take() -> Result<Self, &'static str> {
        let mut state = FS.lock();
        if state.mount_leased { return Err("mount table is busy"); }
        if state.open.iter().any(Option::is_some) {
            return Err("open files prevent a mount-table lease");
        }
        let table = state.mount.take().ok_or("no primary mount installed yet")?;
        state.mount_leased = true;
        Ok(Self { table: Some(table) })
    }

    fn table(&mut self) -> &mut MountTable {
        self.table.as_mut().expect("live mount lease owns its table")
    }
}

impl Drop for PersistentMountLease {
    fn drop(&mut self) {
        if let Some(table) = self.table.take() {
            let mut state = FS.lock();
            state.mount = Some(table);
            state.mount_leased = false;
        }
    }
}

/// Admit an additional persistent mount before calling a device-writing builder.
/// Boot-only: existing open files or another lease refuse before `build` runs.
/// FS is unlocked during `build`; new opens/mount changes refuse Busy until
/// the original table is restored on success, builder error, or early return.
/// The builder must return an already boxed filesystem. Publication and table
/// restoration do not allocate. Diagnostic work inside the builder may allocate.
pub fn add_mount_with<E>(
    point: &str,
    build: impl FnOnce() -> Result<alloc::boxed::Box<dyn aios_vfs::FileSystem>, E>,
) -> Result<(), AddMountError<E>> {
    add_mount_with_admission(point, build, Path::parse, MountTable::prepare_mount)
}

fn add_mount_with_admission<E>(
    point: &str,
    build: impl FnOnce() -> Result<alloc::boxed::Box<dyn aios_vfs::FileSystem>, E>,
    parse: impl FnOnce(&str) -> Result<Path, VfsError>,
    prepare: impl for<'a> FnOnce(&'a mut MountTable, &Path)
        -> Result<MountReservation<'a>, VfsError>,
) -> Result<(), AddMountError<E>> {
    let mut lease = PersistentMountLease::take().map_err(AddMountError::Admission)?;
    let point = parse(point).map_err(|error| AddMountError::Admission(match error {
        VfsError::AllocationRefused => "mount path allocation was refused",
        _ => "invalid mount point",
    }))?;
    let reservation = prepare(lease.table(), &point)
        .map_err(|error| AddMountError::Admission(match error {
            VfsError::AllocationRefused => "mount allocation was refused",
            _ => "mount failed",
        }))?;
    let fs = build().map_err(AddMountError::Build)?;
    reservation.publish(fs);
    Ok(())
}

/// List the entries directly under `dir` on the persistent mount.
///
/// Read-only, and the only accessor here that mints nothing: it takes the
/// same `FS` lock every other entry point takes, resolves `dir` through the
/// same `MountTable::resolve` that `read`/`write` use, and returns a
/// snapshot. No slot is consumed, no handle is created, and no filesystem
/// state changes -- so unlike `open_for_read` it cannot exhaust
/// `MAX_OPEN_FILES` or leave anything behind for a later call to clean up.
///
/// This exists so a caller outside this module can browse a mount without a
/// second, independent route to the `MountTable` (which lives in this
/// module's private `static FS`). It mirrors the `read_dir` call
/// `storage::fsprobe::gate` already makes against the read-only fixture's
/// root; the difference is only that this one is reachable after boot.
///
/// Added 2026-09-24 by the workbuddy desktop-file-workflow lane for the
/// shell's `ls` command. See
/// `docs/WORKBUDDY_DESKTOP_FILE_WORKFLOW_20260924.md`; the storage owner
/// should review this hunk before integration.
pub fn list_dir(dir_bytes: &[u8]) -> Result<alloc::vec::Vec<aios_vfs::DirEntry>, VfsError> {
    let dir_str = core::str::from_utf8(dir_bytes).map_err(|_| VfsError::InvalidPath)?;
    let path = Path::parse(dir_str)?;
    let mut s = FS.lock();
    let mount = s.mount_mut()?;
    let aios_vfs::Resolved { fs, sub, .. } = mount.resolve(&path)?;
    fs.read_dir(&sub)
}

/// Delete the file at `path` on the persistent mount.
///
/// **Destructive and irreversible.** There is no trash and no undo, and this
/// kernel has no journal that could put the name back; the directory entry is
/// retired and the data chain is freed. A caller that is not a console
/// command should think twice before using this.
///
/// Refuses a directory (`VfsError::IsDir`) and a missing path
/// (`VfsError::NotFound`). On a read-only medium the refusal surfaces as
/// `VfsError::Io`, for the same reason `create_for_write`'s does -- see
/// `storage/fsprobe.rs:365-373` and the `CreateRefused` note in
/// `kernel/src/filecmd.rs`.
///
/// Added 2026-09-24 by the workbuddy desktop-file-workflow lane alongside
/// `list_dir`; the storage owner should review this hunk before integration.
pub fn remove_file(path_bytes: &[u8]) -> Result<(), VfsError> {
    let path_str = core::str::from_utf8(path_bytes).map_err(|_| VfsError::InvalidPath)?;
    let path = Path::parse(path_str)?;
    let mut s = FS.lock();
    let mount = s.mount_mut()?;
    let aios_vfs::Resolved { fs, sub, .. } = mount.resolve(&path)?;
    fs.remove(&sub)
}

/// Open `path` for reading against the persistent mount. Returns a slot id
/// (the `object_id` a `Handle` of kind `ObjectKind::File` will carry) or
/// `Err` if there is no mount, the path is invalid/not found, or the
/// `MAX_OPEN_FILES` quota is exhausted.
pub fn open_for_read(path_bytes: &[u8]) -> Result<u64, VfsError> {
    // Path-scoped, one-shot fault (see `FaultPlan`): refuse the reopen.
    // Checked **before** any FAT32 work, so this models "the open could not be
    // completed" rather than "the path is absent" -- a caller that has just
    // written the path must not be told it vanished.
    if fault_take_open(path_bytes) {
        return Err(VfsError::Io);
    }
    open_common(path_bytes, OpenFlags::READ)
}

/// Open `path` for writing against the persistent mount, creating it if it
/// does not already exist (`OpenFlags::CREATE` -- append/create, never
/// silently truncate; see `docs/PERSISTENT_WRITE_DESIGN.md`). Refuses
/// before any FAT32-level state changes if the underlying mount is
/// read-only, via the exact same `BlockPortDevice::write_sector` check
/// `storage::fsprobe::gate`'s own boot-time refusal proof already
/// exercises -- no separate read-only check is added here.
pub fn create_for_write(path_bytes: &[u8]) -> Result<u64, VfsError> {
    open_common(path_bytes, OpenFlags::CREATE)
}

/// Open `path` for writing, **replacing** whatever it held: `OpenFlags::CREATE`
/// with `truncate` set, so an existing file's recorded size goes to zero as
/// part of this open and the first write lands on an empty file.
///
/// Separate from `create_for_write` because that accessor's append semantics is
/// a documented and tested property of the syscall path
/// (`docs/PERSISTENT_WRITE_DESIGN.md`, pinned by `write.repeated_create_appends`)
/// which an interactive `save` wants the opposite of. Nothing about the
/// existing accessor changes.
///
/// Why truncate in the open rather than delete-then-create: the size update is
/// the step that fails on a medium which refuses writes, and it fails *before*
/// this call returns a handle, so a refused replace leaves the file named and
/// intact with its old content. Delete-first would already have retired the
/// name. `filecmd.save_replaces` asserts that difference on the read-only mount.
///
/// The old cluster chain stays allocated -- `set_file_size` changes the size
/// field and nothing else -- so a replace that shrinks a file does not return
/// clusters to the volume. That is the trade for keeping the name alive, and it
/// is the same shape as an overwrite already had.
pub fn create_for_replace(path_bytes: &[u8]) -> Result<u64, VfsError> {
    open_common(
        path_bytes,
        OpenFlags {
            truncate: true,
            ..OpenFlags::CREATE
        },
    )
}

/// Write `buf` (already capped by the syscall layer) to the file at
/// `slot`, at its current cursor. The caller must already have resolved a
/// live, rights-checked `Handle` naming this `slot` through
/// `proc::resolve_handle` with `Rights::WRITE` -- identical authorization
/// shape to `read`.
pub fn write(slot: u64, buf: &[u8]) -> Result<usize, VfsError> {
    let slot = slot as usize;
    let mut s = FS.lock();
    if slot >= MAX_OPEN_FILES {
        return Err(VfsError::InvalidPath);
    }
    let entry = s.open[slot].clone().ok_or(VfsError::NotFound)?;
    let path = stored_path(&entry)?;
    let mount = s.mount_mut()?;
    let resolved = mount.resolve(&path)?;
    // Path-scoped, bounded fault injection (see `FaultPlan`). Only the named
    // file is affected. When the fault is binding, the accepted prefix is
    // written **for real**, so a short count here leaves a genuinely truncated
    // record on the medium rather than a claimed-but-absent one.
    if let Some(accept) = fault_take_write(&entry.path_buf[..entry.path_len as usize], buf.len()) {
        if accept == 0 {
            return Err(VfsError::Io);
        }
        let n = resolved.fs.write(entry.vfs_handle, &buf[..accept])?;
        return Ok(core::cmp::min(n, accept));
    }
    resolved.fs.write(entry.vfs_handle, buf)
}

/// Read up to `buf.len()` bytes (already capped by the syscall layer) from
/// the file at `slot`. The caller must already have resolved a live,
/// rights-checked `Handle` naming this `slot` through
/// `proc::resolve_handle` -- that is the sole authorization check; this
/// function only translates a valid slot into VFS bytes.
pub fn read(slot: u64, buf: &mut [u8]) -> Result<usize, VfsError> {
    let slot = slot as usize;
    let mut s = FS.lock();
    if slot >= MAX_OPEN_FILES {
        return Err(VfsError::InvalidPath);
    }
    let entry = s.open[slot].clone().ok_or(VfsError::NotFound)?;
    let path = stored_path(&entry)?;
    let mount = s.mount_mut()?;
    let resolved = mount.resolve(&path)?;
    // Path-scoped, one-shot read fault (see `FaultPlan`). Reports a read error,
    // which is a different fact from "the file is absent" -- the caller must
    // not turn this into "there was nothing there".
    if fault_take_read(&entry.path_buf[..entry.path_len as usize]) {
        return Err(VfsError::Io);
    }
    resolved.fs.read(entry.vfs_handle, buf)
}

/// Return metadata for the file named by `slot`.
///
/// The caller must already have resolved a live, rights-checked `Handle` with
/// `Rights::READ`. The open-entry path is re-resolved through the same mount
/// table as `read`, so this does not introduce a second authorization path.
pub fn stat(slot: u64) -> Result<Stat, VfsError> {
    let slot = slot as usize;
    let mut s = FS.lock();
    if slot >= MAX_OPEN_FILES {
        return Err(VfsError::InvalidPath);
    }
    let entry = s.open[slot].clone().ok_or(VfsError::NotFound)?;
    let path = stored_path(&entry)?;
    let mount = s.mount_mut()?;
    let resolved = mount.resolve(&path)?;
    resolved.fs.stat(&resolved.sub)
}

/// Move the cursor of the file named by `slot`.
///
/// The caller must already have resolved a live, rights-checked `Handle` with
/// `Rights::READ`. The VFS owns the cursor and its checked arithmetic; an
/// invalid displacement returns `VfsError::OutOfRange` without moving it.
pub fn seek(slot: u64, pos: SeekFrom) -> Result<u64, VfsError> {
    let slot = slot as usize;
    let mut s = FS.lock();
    if slot >= MAX_OPEN_FILES {
        return Err(VfsError::InvalidPath);
    }
    let entry = s.open[slot].clone().ok_or(VfsError::NotFound)?;
    let path = stored_path(&entry)?;
    let mount = s.mount_mut()?;
    let resolved = mount.resolve(&path)?;
    resolved.fs.seek(entry.vfs_handle, pos)
}

/// Close `slot`, releasing it back to the pool. A no-op (not an error) if
/// the slot is already closed -- both `close_handle` and `proc::reap` (for
/// every `ObjectKind::File` id still in a dying process's handle table)
/// call this, and either of them may already have raced to it first.
/// This is also the checkpoint's flush point: `FileSystem::close`
/// (`aios_fatfs::FatFilesystem::close`) already calls `self.vol.flush()`
/// before returning -- there is no separate `SYS_FILE_FLUSH` (see
/// `docs/PERSISTENT_WRITE_DESIGN.md`).
///
/// Returns `true` if the slot was open and its flush succeeded, `false`
/// if the slot was open but the flush failed *or could not be confirmed*.
/// **The slot is retired from `FS.open` either way** -- a `false` return
/// reports that data may not have reached the device, not that the
/// handle is still usable; there is nothing left to retry it against. An
/// already-closed or never-opened slot returns `true` (matches the
/// pre-existing no-op-is-not-an-error convention above; there is no
/// flush to have failed).
///
/// Close uses the filesystem identity retained at open. If that mount has
/// disappeared or the backend refuses, the slot is still retired and the
/// flush remains unconfirmed. No path reconstruction or metadata probe is
/// required to discover the owner of a filesystem-local handle.
pub fn close(slot: u64) -> bool {
    close_detailed(slot).is_confirmed()
}

/// Why a close did or did not establish durability.
///
/// This exists so the distinction between "the device cannot flush" and "the
/// flush failed" is available to the kernel's own surfaces. `SYS_HANDLE_CLOSE`
/// returns a single `u64` (`0` / `u64::MAX`), so the **syscall ABI collapses
/// these to one bit** and `userlib::handle_close` cannot tell them apart —
/// which is why the journal's `FlushUnconfirmed` honestly covers both. Where
/// the API does permit the distinction (`filecmd`, the console), it is used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseOutcome {
    /// The slot was already closed, or was never open. There was no flush to
    /// fail, so this is not a failure.
    NoSlot,
    /// The handle was retired and the device **confirmed** a completed flush.
    Flushed,
    /// The handle was retired and the device has no flush capability at all
    /// (`VfsError::Unsupported`). A configuration, not a fault: the writes
    /// may be durable, but nothing established that they are.
    Unsupported,
    /// The handle was retired and the flush was not confirmed — a device
    /// error, a timeout, or (via the fault plan) a flush that was never
    /// reached. The data is not known to be on stable media.
    Failed,
}

impl CloseOutcome {
    /// The single bit `SYS_HANDLE_CLOSE` and every pre-existing caller see.
    /// `Unsupported` is deliberately **false**: a device that cannot flush
    /// must not be reported as having confirmed one.
    pub fn is_confirmed(self) -> bool {
        matches!(self, CloseOutcome::NoSlot | CloseOutcome::Flushed)
    }
}

/// [`close`], but reporting *why*.
pub fn close_detailed(slot: u64) -> CloseOutcome {
    let slot = slot as usize;
    let mut s = FS.lock();
    if slot >= MAX_OPEN_FILES {
        return CloseOutcome::NoSlot;
    }
    if let Some(entry) = s.open[slot].take() {
        // Path-scoped close fault (see `FaultPlan`): report an unconfirmed
        // flush **without running it**. The slot is already retired above, so
        // this matches the existing fallback's contract exactly -- and it
        // models "the flush was never reached", not lost media.
        if fault_take_close(&entry.path_buf[..entry.path_len as usize]) {
            return CloseOutcome::Failed;
        }
        let poisoned = POISON_RESOLVE_ON_CLOSE.swap(false, core::sync::atomic::Ordering::SeqCst);
        if !poisoned {
            if let Some(mount) = s.mount.as_mut() {
                return match mount.close_routed(&entry.close_route, entry.vfs_handle) {
                    Ok(()) => CloseOutcome::Flushed,
                    Err(VfsError::Unsupported) => CloseOutcome::Unsupported,
                    Err(_) => CloseOutcome::Failed,
                };
            }
        }
        // The slot is retired (above), but the underlying object's own
        // close/flush never ran because its filesystem was unavailable --
        // report that as an unconfirmed flush, not a success.
        return CloseOutcome::Failed;
    }
    CloseOutcome::NoSlot
}

/// Count of currently open files, for diagnostics/tests (resource-count
/// proof: repeated open/read/close must return this to its starting value).
pub fn open_count() -> usize {
    FS.lock().open.iter().filter(|e| e.is_some()).count()
}

/// Whether the persistent mount has been installed. Tests use this to skip
/// (not fail) on a profile with no fixture device -- the same "not a
/// failure" convention `storage::probe`/`fsprobe` already use.
pub fn mount_installed() -> bool {
    let state = FS.lock();
    state.mount.is_some() || state.mount_leased
}

/// Whether `point` (e.g. `/wdata`) is currently a live mount -- tests use
/// this to skip (not fail) on a profile that does not enable
/// `virtio_fatfs_rw`, the same convention `mount_installed` already
/// provides for the primary read-only mount.
pub fn mount_available(point: &str) -> bool {
    let mut s = FS.lock();
    let Ok(p) = Path::parse(point) else {
        return false;
    };
    match s.mount.as_mut() {
        Some(mount) => mount.resolve(&p).is_ok(),
        None => false,
    }
}
