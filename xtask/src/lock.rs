//! Mutual exclusion for QEMU boots.
//!
//! Two concurrent TCG + OVMF boots on the same host stall at the `BdsDxe`
//! prompt and never hand off to the kernel: the firmware cannot read the IDE
//! disk and parks on the boot-manager menu. Every harness path that launches a
//! VM must therefore take a process-wide lock and hold it for the entire time
//! the guest is alive, so a second concurrent `cargo run ... test` (another
//! worktree, another terminal, or a stray `make test-qemu`) waits instead of
//! racing into a firmware stall.
//!
//! The lock is an atomic `mkdir /tmp/aios-qemu-lock`: `mkdir` fails if the
//! directory already exists, so the create is the contested operation. The
//! directory is removed (`rmdir`) when the lock is released. If the lock is
//! already held, the harness polls (≈1s) until it frees — it never races, and
//! it never runs QEMU without holding it.
//!
//! [`QemuLock`] is RAII: it removes the directory from its `Drop` impl, so the
//! lock is released on every exit path (normal return, early `?`, panic
//! unwind).
//!
//! ## The lock covers the whole run, not just the guest
//!
//! A command (`test`, `stress-boot`, `smp-matrix`, `qemu`) takes the lock
//! *before* it builds anything and holds it until it returns — not just
//! around the QEMU spawn. Serializing only the spawn is not enough: the build
//! and the run-environment preparation (copying a 48 MiB disk, creating and
//! `sync_all`-ing a scratch disk) are heavy I/O, and a guest that boots while
//! a second suite is doing that work stalls in the firmware with the *same*
//! `BdsDxe` signature as two concurrent guests (see `scripts/concurrency-check.sh`).
//!
//! Because a command holds the lock across calls that acquire it again
//! (`qemu::launch_qemu`), acquisition is re-entrant **per thread**: an inner
//! acquire for a directory this thread already owns returns a non-owning
//! guard instead of deadlocking against its own directory.
//!
//! ## Wrappers must not pre-create this directory
//!
//! The harness takes the lock itself, so a wrapper (`make`, CI) that creates
//! `/tmp/aios-qemu-lock` before invoking the suite deadlocks against it: the
//! harness then waits for a lock that it is itself holding. Wrappers must not
//! create it; `cargo xtask cleanup --release-lock` is the recovery path when a
//! killed harness leaves the directory behind.

use std::cell::RefCell;
use std::env;
use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

/// Default lock directory. Override with [`QEMU_LOCK_ENV`].
pub const DEFAULT_LOCK_PATH: &str = "/tmp/aios-qemu-lock";
/// Environment variable naming the lock directory.
pub const QEMU_LOCK_ENV: &str = "AIOS_QEMU_LOCK";
/// Environment variable capping how long to wait for the lock (seconds).
pub const QEMU_LOCK_TIMEOUT_ENV: &str = "AIOS_QEMU_LOCK_TIMEOUT";

/// How long to wait for a contended lock before giving up (seconds).
const DEFAULT_LOCK_TIMEOUT_SECS: u64 = 1800; // 30 minutes
/// Poll interval while waiting for the lock to free.
const LOCK_POLL: Duration = Duration::from_secs(1);

/// Resolve the lock directory from the environment, falling back to the
/// canonical `/tmp/aios-qemu-lock`.
pub fn lock_path() -> PathBuf {
    if let Ok(dir) = env::var(QEMU_LOCK_ENV) {
        let dir = dir.trim();
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    PathBuf::from(DEFAULT_LOCK_PATH)
}

// The lock directory this thread currently owns, if any.
//
// Only used to make acquisition re-entrant for the thread that already holds
// it; it is *not* what makes the lock exclusive (the directory is).
thread_local! {
    static OWNED: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// A held QEMU mutual-exclusion lock.
///
/// Construct via [`QemuLock::acquire`]. While the guard is alive, no other
/// process (in this or another worktree) can launch a QEMU guest. Dropping the
/// *owning* guard releases the directory; a nested guard for a directory this
/// thread already owns releases nothing.
pub struct QemuLock {
    path: PathBuf,
    held: bool,
    /// The thread's previous owner, restored when this guard releases.
    previous: Option<PathBuf>,
}

impl QemuLock {
    /// Take the lock at the canonical directory ([`lock_path`]).
    ///
    /// `mkdir`s the lock directory, retrying every second until it appears or
    /// [`QEMU_LOCK_TIMEOUT_ENV`] (default [`DEFAULT_LOCK_TIMEOUT_SECS`]) elapses.
    pub fn acquire() -> io::Result<Self> {
        let path = lock_path();
        let timeout = env::var(QEMU_LOCK_TIMEOUT_ENV)
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_LOCK_TIMEOUT_SECS);
        Self::acquire_at(&path, timeout)
    }

    /// Take the lock at `path`, waiting up to `timeout_secs` while contended.
    ///
    /// Exposed for tests and callers that manage the lock directory themselves;
    /// production code uses [`QemuLock::acquire`].
    ///
    /// Re-entrant for the owning thread: if this thread already owns `path`, a
    /// non-owning guard is returned immediately. Without that, a command-level
    /// guard would deadlock against `qemu::launch_qemu`'s own `acquire`.
    pub fn acquire_at(path: &Path, timeout_secs: u64) -> io::Result<Self> {
        let already_owned = OWNED.with(|owned| owned.borrow().as_deref() == Some(path));
        if already_owned {
            return Ok(QemuLock {
                path: path.to_path_buf(),
                held: false,
                previous: None,
            });
        }

        let deadline = Instant::now() + Duration::from_secs(timeout_secs);

        loop {
            match fs::create_dir(path) {
                Ok(()) => {
                    let previous =
                        OWNED.with(|owned| owned.borrow_mut().replace(path.to_path_buf()));
                    return Ok(QemuLock {
                        path: path.to_path_buf(),
                        held: true,
                        previous,
                    });
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            format!(
                                "could not acquire QEMU lock {} within {timeout_secs}s; a \
                                 previous run may not have released it — run `cargo xtask \
                                 cleanup --release-lock` or remove the directory manually",
                                path.display()
                            ),
                        ));
                    }
                    thread::sleep(LOCK_POLL);
                }
                Err(err) => {
                    return Err(io::Error::new(
                        err.kind(),
                        format!("could not create QEMU lock {}: {err}", path.display()),
                    ));
                }
            }
        }
    }

    /// Is this guard currently holding the lock?
    #[allow(dead_code)]
    pub fn is_held(&self) -> bool {
        self.held
    }
}

impl Drop for QemuLock {
    fn drop(&mut self) {
        if self.held {
            // Best-effort: we only ever hold our own lock, so a racing rmdir is
            // not expected, but ignore any error — a stale lock that vanished on
            // its own is the least-bad outcome.
            let _ = fs::remove_dir(&self.path);
            OWNED.with(|owned| *owned.borrow_mut() = self.previous.take());
            self.held = false;
        }
    }
}

/// Remove the lock directory unconditionally, e.g. during emergency cleanup.
///
/// Used by `cargo xtask cleanup --release-lock` so an operator can clear a stuck
/// lock left behind by a process that was killed before its `Drop` ran.
pub fn force_release() -> io::Result<()> {
    force_release_at(&lock_path())
}

/// Variant of [`force_release`] for an explicit lock directory.
pub fn force_release_at(path: &Path) -> io::Result<()> {
    match fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

// ── Guest slot pool (floor-wide concurrency cap) ────────────────────────────
//
// Caps the number of QEMU guests running at once across all worktrees/agents.
// Instead of one global lock, there is a pool of N slot files in the shared
// harness directory; a guest holds one (or two for --smp 8) for its whole
// lifetime. flock(LOCK_EX) on a slot file gives cross-process exclusion and
// is released automatically when the process dies (crash-safe).

/// Environment variable capping concurrent guests.
pub const MAX_GUESTS_ENV: &str = "AIOS_MAX_GUESTS";
/// Default cap.
pub const DEFAULT_MAX_GUESTS: usize = 3;

/// Resolve the slot pool size.
pub fn max_guests() -> usize {
    std::env::var(MAX_GUESTS_ENV)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_MAX_GUESTS)
}

/// Directory holding the slot files (shared across worktrees).
pub fn slots_dir() -> PathBuf {
    crate::run::artifacts_root().join("slots")
}

thread_local! {
    static OWNED_SLOTS: std::cell::RefCell<usize> = std::cell::RefCell::new(0);
}

/// A held guest slot (or slots). Dropping releases them.
pub struct GuestSlot {
    files: Vec<std::fs::File>,
    count: usize,
    held: bool,
    previous: usize,
}

impl GuestSlot {
    /// Acquire `count` slots, waiting until enough are free.
    ///
    /// Default wait is 3600s, overridable by `AIOS_GUEST_SLOT_TIMEOUT`
    /// (0 = wait forever).
    pub fn acquire(count: usize) -> io::Result<Self> {
        let timeout = std::env::var("AIOS_GUEST_SLOT_TIMEOUT")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(3600);
        Self::acquire_at(&slots_dir(), max_guests(), count, timeout)
    }

    /// Acquire `count` slots in `dir` with pool size `n`, for tests.
    pub fn acquire_at(dir: &Path, n: usize, count: usize, timeout_secs: u64) -> io::Result<Self> {
        let count = count.max(1);
        let already = OWNED_SLOTS.with(|o| *o.borrow());
        if already > 0 {
            return Ok(GuestSlot {
                files: Vec::new(),
                count,
                held: false,
                previous: already,
            });
        }

        fs::create_dir_all(dir)?;
        let deadline = if timeout_secs == 0 {
            None
        } else {
            Some(std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs))
        };

        let mut last_print = std::time::Instant::now() - std::time::Duration::from_secs(31);

        loop {
            let mut acquired: Vec<(usize, std::fs::File)> = Vec::new();
            for i in 0..n {
                if acquired.len() >= count {
                    break;
                }
                let path = dir.join(i.to_string());
                let file = fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(false)
                    .open(&path)?;
                let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
                if rc == 0 {
                    acquired.push((i, file));
                }
            }

            if acquired.len() >= count {
                // Write holder info to each slot file.
                let worktree = std::env::current_dir()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                for (_i, f) in acquired.iter_mut() {
                    let info = format!("pid={} worktree={} started={}\n", std::process::id(), worktree, now);
                    use std::io::Write;
                    let _ = f.write_all(info.as_bytes());
                    let _ = f.sync_all();
                }
                let files: Vec<std::fs::File> = acquired.into_iter().map(|(_, f)| f).collect();
                OWNED_SLOTS.with(|o| {
                    let mut b = o.borrow_mut();
                    *b = count;
                });
                return Ok(GuestSlot {
                    files,
                    count,
                    held: true,
                    previous: 0,
                });
            }
            drop(acquired);

            // Print waiting line at most every 30s.
            let mut running = 0usize;
            for i in 0..n {
                let path = dir.join(i.to_string());
                if let Ok(file) = fs::OpenOptions::new().write(true).open(&path) {
                    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
                    if rc != 0 {
                        running += 1;
                    }
                    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN); }
                }
            }
            if last_print.elapsed() >= std::time::Duration::from_secs(30) {
                eprintln!("waiting for guest slot ({} running)", running);
                last_print = std::time::Instant::now();
            }

            if let Some(dl) = deadline {
                if std::time::Instant::now() >= dl {
                    // Name the holders.
                    eprintln!("guest slot wait timed out; holders:");
                    for i in 0..n {
                        let path = dir.join(i.to_string());
                        if let Ok(contents) = std::fs::read_to_string(&path) {
                            eprintln!("  slot {}: {}", i, contents.trim());
                        }
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "could not acquire guest slot",
                    ));
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
}

impl Drop for GuestSlot {
    fn drop(&mut self) {
        if self.held {
            // Truncate holder info, then close (releases flock).
            for f in self.files.iter_mut() {
                use std::io::Seek;
                let _ = f.set_len(0);
                let _ = f.seek(std::io::SeekFrom::Start(0));
            }
            self.files.clear();
            OWNED_SLOTS.with(|o| *o.borrow_mut() = self.previous);
            self.held = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration as StdDuration;

    /// Build a private lock path so tests never touch the real one. Unique per
    /// call (pid + nanos + a counter) so parallel tests do not collide.
    fn private_lock_path(tag: &str) -> PathBuf {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        crate::run::temp_base().join(format!(
            "aios-qemu-lock-{tag}-{}-{seq}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    /// A freshly acquired lock creates the directory and dropping it removes it.
    #[test]
    fn acquire_creates_and_drop_removes() {
        let path = private_lock_path("basic");
        assert!(!path.exists(), "test lock already present");

        let lock = QemuLock::acquire_at(&path, 5).expect("acquire");
        assert!(lock.is_held());
        assert!(path.exists(), "lock directory not created");

        drop(lock);
        assert!(!path.exists(), "lock directory not removed on drop");
    }

    /// A second acquire while the lock is held blocks, then succeeds once the
    /// first guard is dropped.
    #[test]
    fn second_holder_waits_for_release() {
        let path = private_lock_path("wait");
        let first = QemuLock::acquire_at(&path, 30).expect("first acquire");
        assert!(path.exists());

        let released = Arc::new(AtomicBool::new(false));
        let released_clone = released.clone();
        let waiter = std::thread::spawn(move || {
            let guard = QemuLock::acquire_at(&path, 30).expect("waiter acquire");
            released_clone.store(true, Ordering::SeqCst);
            drop(guard);
        });

        // The waiter must NOT have proceeded while we hold the lock.
        std::thread::sleep(StdDuration::from_millis(300));
        assert!(
            !released.load(Ordering::SeqCst),
            "second holder acquired the lock while it was still held"
        );

        // Release: the waiter should now succeed.
        drop(first);
        waiter.join().expect("waiter thread panicked");
        assert!(released.load(Ordering::SeqCst));
    }

    /// `force_release` clears a stuck lock even though we never held it.
    #[test]
    fn force_release_clears_a_stuck_lock() {
        let path = private_lock_path("force");
        fs::create_dir_all(&path).expect("create stuck lock");
        assert!(path.exists());

        force_release_at(&path).expect("force release");
        assert!(!path.exists(), "stuck lock not cleared");
    }

    /// A command-level guard serializes the whole run, so `launch_qemu`'s own
    /// `acquire` nests inside it. That inner acquire must return instead of
    /// waiting for a directory we already own — otherwise every suite
    /// deadlocks against itself.
    #[test]
    fn an_inner_acquire_does_not_deadlock_against_the_outer_guard() {
        let path = private_lock_path("reentrant");
        let outer = QemuLock::acquire_at(&path, 5).expect("outer acquire");
        assert!(outer.is_held());
        assert!(path.exists());

        // The inner guard must return at once (the test would otherwise block
        // for the full 5s budget and then fail).
        let inner = QemuLock::acquire_at(&path, 5).expect("inner acquire");
        assert!(!inner.is_held(), "the inner guard must not claim ownership");

        // Dropping the inner guard must not release the outer guard's lock.
        drop(inner);
        assert!(
            path.exists(),
            "the inner guard released the outer guard's lock"
        );

        drop(outer);
        assert!(!path.exists(), "the outer guard did not release the lock");

        // After everything is released the lock is acquirable again.
        let again = QemuLock::acquire_at(&path, 5).expect("re-acquire");
        assert!(again.is_held());
        drop(again);
    }

    /// A lock created by something other than [`QemuLock`] still blocks us until
    /// it is removed — proving the mechanism is purely advisory via the
    /// directory, not via any in-process state.
    #[test]
    fn foreign_lock_is_honored() {
        let path = private_lock_path("foreign");
        fs::create_dir_all(&path).expect("create foreign lock");

        let acquired = Arc::new(AtomicBool::new(false));
        let acquired_clone = acquired.clone();
        let waiter_path = path.clone();
        let waiter = std::thread::spawn(move || {
            // The foreign lock is removed by the main thread well within the
            // budget, so this must eventually succeed.
            let _g = QemuLock::acquire_at(&waiter_path, 30).expect("acquire after foreign removed");
            acquired_clone.store(true, Ordering::SeqCst);
        });

        std::thread::sleep(StdDuration::from_millis(200));
        assert!(
            !acquired.load(Ordering::SeqCst),
            "acquired while foreign lock held"
        );
        fs::remove_dir_all(&path).expect("remove foreign lock");
        waiter.join().expect("waiter panicked");
        assert!(acquired.load(Ordering::SeqCst));
    }

    #[test]
    fn guest_slot_caps_concurrency() {
        use std::sync::atomic::{AtomicU64, Ordering as O};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, O::Relaxed);
        let root = crate::run::temp_base().join(format!(
            "aios-slot-test-{}-{}",
            std::process::id(),
            seq
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("mkdir");
        let dir = root.join("slots");
        // Spawn a child process that holds 2 slots (max 2) for 2 seconds.
        let exe = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent().unwrap()
            .join("target/release/xtask");
        let mut child = std::process::Command::new(&exe)
            .args(["hold-slots", dir.to_str().unwrap(), "2", "2"])
            .spawn()
            .expect("spawn hold-slots");
        // Give the child time to acquire.
        std::thread::sleep(std::time::Duration::from_millis(500));
        // A third acquire must not succeed within a short timeout.
        let (tx, rx) = std::sync::mpsc::channel();
        let dir2 = dir.clone();
        let waiter = std::thread::spawn(move || {
            let res = GuestSlot::acquire_at(&dir2, 2, 1, 1);
            let _ = tx.send(res.is_ok());
        });
        let acquired = rx.recv_timeout(std::time::Duration::from_millis(200)).unwrap_or(false);
        assert!(!acquired, "third slot acquired while pool full");
        drop(waiter);
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn guest_slot_waiter_succeeds_after_holder_releases() {
        use std::sync::atomic::{AtomicU64, Ordering as O};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, O::Relaxed);
        let root = crate::run::temp_base().join(format!(
            "aios-slot-wait-{}-{}",
            std::process::id(),
            seq
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("mkdir");
        let dir = root.join("slots");

        // Holder holds 2 slots (max 2) for 2 seconds (> old 30s? no, but use short).
        let exe = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent().unwrap()
            .join("target/release/xtask");
        let mut child = std::process::Command::new(&exe)
            .args(["hold-slots", dir.to_str().unwrap(), "2", "2"])
            .spawn()
            .expect("spawn hold-slots");
        std::thread::sleep(std::time::Duration::from_millis(500));

        // Waiter with a 5s timeout succeeds when holder releases at 2s.
        let dir2 = dir.clone();
        let waiter = std::thread::spawn(move || {
            GuestSlot::acquire_at(&dir2, 2, 1, 5).is_ok()
        });
        let ok = waiter.join().expect("waiter");
        assert!(ok, "waiter did not acquire slot after holder released");
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&root);
    }
}
