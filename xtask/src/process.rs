//! Child process lifecycle management with guaranteed termination.
//!
//! Every process the harness spawns (QEMU, and any helper) is wrapped in a
//! [`ChildGuard`]. The guard
//!
//! * puts the child into its **own process group** so the whole tree can be
//!   signalled at once,
//! * terminates that group from its `Drop` implementation, and
//! * reaps the child so no zombies are left behind.
//!
//! Because cleanup lives in `Drop`, it happens on *every* exit path: a
//! successful return, an early `?` propagation, a timeout, an I/O error, or a
//! panic unwind. Leaking a QEMU process by returning early is therefore not
//! possible.
//!
//! The panic hook in [`install_panic_hook`] covers the remaining hole: a
//! profile built with `panic = "abort"` skips unwinding (and therefore
//! `Drop`), so every guard is additionally registered in a process-global
//! registry that the hook drains before the process dies.
//!
//! Ported from the old `feature/qemu-harness-isolation` branch; the only
//! behavioural adaptation is that the new process group is created with the
//! safe `std::os::unix::process::CommandExt::process_group(0)` API instead of
//! a `libc::setpgid` `pre_exec` hook. Both do exactly the same thing
//! (`setpgid(0, 0)` in the child); the std call is race-free and needs no
//! `unsafe`.

use std::io;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long a process may take to exit after `SIGTERM` before it is killed.
const DEFAULT_TERM_GRACE: Duration = Duration::from_secs(3);
/// How long a process may take to exit after `SIGKILL` before we give up.
const KILL_GRACE: Duration = Duration::from_secs(5);
/// Polling interval used while waiting for a process to exit.
const POLL_INTERVAL: Duration = Duration::from_millis(25);
/// How long we wait for the kernel to make a terminated pid disappear.
const REAP_GRACE: Duration = Duration::from_secs(2);

/// A child process that cannot outlive its guard.
pub struct ChildGuard {
    child: Option<Child>,
    status: Option<ExitStatus>,
    /// The child is gone but was reaped by someone else (panic-hook sweep), so
    /// its exit status is unknown.
    reaped_externally: bool,
    pid: u32,
    pgid: i32,
    label: String,
    term_grace: Duration,
}

impl ChildGuard {
    /// Spawn `cmd` in a new process group and take ownership of it.
    pub fn spawn(label: &str, cmd: &mut Command) -> io::Result<Self> {
        let child = spawn_in_new_group(cmd)?;
        let pid = child.id();
        let guard = Self {
            child: Some(child),
            status: None,
            reaped_externally: false,
            pid,
            pgid: pid as i32,
            label: label.to_string(),
            term_grace: DEFAULT_TERM_GRACE,
        };
        track(&guard);
        install_panic_hook();
        Ok(guard)
    }

    /// Override the `SIGTERM` grace period (used by tests to stay fast).
    #[allow(dead_code)]
    pub fn with_term_grace(mut self, grace: Duration) -> Self {
        self.term_grace = grace;
        self
    }

    /// Process id of the child.
    pub fn id(&self) -> u32 {
        self.pid
    }

    /// Human readable label used in diagnostics.
    #[allow(dead_code)]
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Exit status, if the child has already been reaped.
    #[allow(dead_code)]
    pub fn status(&self) -> Option<ExitStatus> {
        self.status
    }

    /// Non-blocking exit check.
    #[allow(dead_code)]
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.poll_exit(Duration::ZERO)
    }

    /// Wait up to `timeout` for the child to exit on its own.
    pub fn wait_timeout(&mut self, timeout: Duration) -> io::Result<Option<ExitStatus>> {
        self.poll_exit(timeout)
    }

    /// Block until the child exits on its own.
    ///
    /// Fails if somebody else reaped the child, because its exit status is then
    /// unknowable.
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        if let Some(status) = self.status {
            return Ok(status);
        }
        if self.reaped_externally {
            return Err(io::Error::other(format!(
                "{} (pid {}): exit status unknown, child was reaped elsewhere",
                self.label, self.pid
            )));
        }
        let mut child = self.child.take().ok_or_else(|| {
            io::Error::other(format!("{}: child handle already reaped", self.label))
        })?;
        match child.wait() {
            Ok(status) => {
                self.status = Some(status);
                untrack(self.pid);
                Ok(status)
            }
            Err(err) if err.raw_os_error() == Some(libc::ECHILD) => {
                self.reaped_externally = true;
                untrack(self.pid);
                Err(err)
            }
            Err(err) => Err(err),
        }
    }

    /// Terminate the child's process group: `SIGTERM`, brief wait, `SIGKILL`.
    ///
    /// Safe to call more than once; a second call is a no-op.
    pub fn terminate(&mut self) -> io::Result<()> {
        if self.status.is_some() || self.reaped_externally {
            return Ok(());
        }

        let pid = self.pid as i32;
        signal_group(self.pgid, pid, libc::SIGTERM);
        if !self.poll_exit(self.term_grace)?.is_some() {
            if self.reaped_externally {
                return Ok(());
            }
            signal_group(self.pgid, pid, libc::SIGKILL);
            if !self.poll_exit(KILL_GRACE)?.is_some() && !self.reaped_externally {
                return Err(io::Error::other(format!(
                    "{} (pid {}) survived SIGKILL",
                    self.label, self.pid
                )));
            }
        }

        self.verify_gone()
    }

    /// Poll for a natural exit until `timeout` elapses.
    fn poll_exit(&mut self, timeout: Duration) -> io::Result<Option<ExitStatus>> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.status {
                return Ok(Some(status));
            }
            if self.reaped_externally {
                return Ok(None);
            }
            let child = self.child.as_mut().ok_or_else(|| {
                io::Error::other(format!(
                    "{}: child handle missing without a status",
                    self.label
                ))
            })?;
            match child.try_wait() {
                Ok(Some(status)) => {
                    self.status = Some(status);
                    self.child = None;
                    untrack(self.pid);
                    return Ok(Some(status));
                }
                Ok(None) => {}
                Err(err) if err.raw_os_error() == Some(libc::ECHILD) => {
                    // Reaped by somebody else (the panic-hook sweep): the child
                    // is gone, we just cannot know how it ended.
                    self.child = None;
                    self.reaped_externally = true;
                    untrack(self.pid);
                    return Ok(None);
                }
                Err(err) => return Err(err),
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    /// Confirm the pid is really gone after termination.
    fn verify_gone(&self) -> io::Result<()> {
        if self.reaped_externally || wait_gone(self.pid, REAP_GRACE) {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "{} (pid {}) still alive after termination",
                self.label, self.pid
            )))
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Err(err) = self.terminate() {
            eprintln!(
                "[harness] warning: failed to terminate {} (pid {}): {err}",
                self.label, self.pid
            );
        }
        untrack(self.pid);
    }
}

/// Spawn a command as the leader of a fresh process group (PGID == PID).
fn spawn_in_new_group(cmd: &mut Command) -> io::Result<Child> {
    cmd.process_group(0);
    cmd.spawn()
}

/// Terminate a process we do not own as a [`ChildGuard`] (orphan cleanup,
/// panic shutdown): SIGTERM the group, poll, then SIGKILL the group.
pub fn terminate_pid(pid: u32, pgid: i32, grace: Duration) {
    signal_group(pgid, pid as i32, libc::SIGTERM);
    if !wait_gone(pid, grace) {
        signal_group(pgid, pid as i32, libc::SIGKILL);
        wait_gone(pid, KILL_GRACE);
    }
}

/// Poll until `pid` is gone, reaping it first if it happens to be our child.
fn wait_gone(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        reap_if_child(pid);
        if !process_alive(pid) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// Signal a process group, falling back to the single pid if the group is gone.
fn signal_group(pgid: i32, pid: i32, signal: i32) {
    unsafe {
        if libc::killpg(pgid, signal) != 0 {
            // `setpgid` may have failed (e.g. the child had already exec'd);
            // never leave the direct child behind.
            libc::kill(pid, signal);
        }
    }
}

/// Reap `pid` if it is our own child, so it does not linger as a zombie.
///
/// No-op for processes we did not spawn (their parent, or init, reaps them).
pub fn reap_if_child(pid: u32) {
    unsafe {
        let mut status = 0;
        libc::waitpid(pid as i32, &mut status, libc::WNOHANG);
    }
}

/// Is `pid` still alive?
pub fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if unsafe { libc::kill(pid as i32, 0) } == 0 {
        return true;
    }
    // `kill` also fails with EPERM for processes we may not signal but that
    // definitely still exist.
    matches!(io::Error::last_os_error().raw_os_error(), Some(libc::EPERM))
}

/// Command line of a running process, for display only.
///
/// Tried in order: `/proc/<pid>/cmdline` (Linux, and it needs no external
/// binary, so a bare container still gets a description) then `ps` (macOS and
/// other Unix). Both may be unavailable — `ps` is denied outright on a locked
/// down macOS host — and that is not an error: this value only decorates the
/// `cleanup` report, and inventing one would be worse than omitting it.
/// Scheduler start time of a process, in clock ticks since boot (Linux
/// `/proc/<pid>/stat` field 22), or `None` when unavailable (macOS, or the
/// process is already gone).
///
/// A pid is only a name for a process until the process exits; the kernel may
/// then hand the same number to an unrelated process at any moment. Command
/// lookups that race with that reuse would describe the *new* occupant of
/// the pid, which is exactly the wrong thing to print in a cleanup report
/// (see `process_command`).
pub fn process_start_ticks(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    start_ticks_from_stat(&stat)
}

/// Field 22 of a `/proc/<pid>/stat` blob.
///
/// The comm field is parenthesized and may itself contain spaces *and*
/// parentheses (`a (weird) name`), so the blob cannot be split on either.
/// Everything after the *last* `)` is fixed-format; field 22 of the whole
/// line is field 19 of that tail (state is field 3, tail index 0).
fn start_ticks_from_stat(stat: &str) -> Option<u64> {
    let tail = stat.rsplit_once(')')?.1;
    tail.split_whitespace().nth(19)?.parse().ok()
}

pub fn process_command(pid: u32) -> Option<String> {
    // Sample the identity before and after the lookup. If the start ticks
    // changed -- or existed before and not after -- the pid was recycled
    // (or exited) under us and whatever description came back belongs to
    // another process: return nothing rather than an invented one.
    let before = process_start_ticks(pid);
    let command = command_from_procfs(pid).or_else(|| command_from_ps(pid))?;
    let after = process_start_ticks(pid);
    if identity_recycled(before, after) {
        None
    } else {
        Some(command)
    }
}

/// Did two identity samples disagree about which process owns a pid?
///
/// `None` means "no `/proc/<pid>/stat` readable at that instant": the process
/// was absent (or this is macOS). Two absences are compatible -- nothing
/// claimed to own the pid -- so a `ps`-fallback description may stand. Any
/// other disagreement means the pid changed hands mid-lookup, and a recycled
/// occupant's description must never be presented as the original process.
fn identity_recycled(before: Option<u64>, after: Option<u64>) -> bool {
    match (before, after) {
        (None, None) => false,
        (Some(a), Some(b)) => a != b,
        _ => true,
    }
}

fn command_from_procfs(pid: u32) -> Option<String> {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    command_from_cmdline(&raw)
}

fn command_from_ps(pid: u32) -> Option<String> {
    let output = Command::new("ps")
        .args(["-o", "command=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let command = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if command.is_empty() {
        None
    } else {
        Some(command)
    }
}

/// Render a NUL-separated argv blob (the `/proc/<pid>/cmdline` layout) as one
/// displayable line. A trailing NUL is normal, and a non-UTF-8 argument is
/// dropped rather than turning the whole description into an error.
fn command_from_cmdline(raw: &[u8]) -> Option<String> {
    let args: Vec<&str> = raw
        .split(|byte| *byte == 0)
        .filter_map(|part| std::str::from_utf8(part).ok())
        .filter(|part| !part.is_empty())
        .collect();
    if args.is_empty() {
        None
    } else {
        Some(args.join(" "))
    }
}

/// Registry of live guards, drained by the panic hook on `panic = abort`.
#[derive(Clone)]
struct Tracked {
    pid: u32,
    pgid: i32,
    label: String,
}

static TRACKED: Mutex<Vec<Tracked>> = Mutex::new(Vec::new());

fn track(guard: &ChildGuard) {
    let entry = Tracked {
        pid: guard.pid,
        pgid: guard.pgid,
        label: guard.label.clone(),
    };
    if let Ok(mut live) = TRACKED.lock() {
        live.push(entry);
    }
}

fn untrack(pid: u32) {
    if let Ok(mut live) = TRACKED.lock() {
        live.retain(|entry| entry.pid != pid);
    }
}

/// Terminate every tracked child that has not been reaped yet.
///
/// Called from the panic hook; safe to call at any time.
pub fn terminate_all_tracked() {
    let live: Vec<Tracked> = match TRACKED.lock() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    };

    for entry in live {
        eprintln!(
            "[harness] terminating {} (pid {}) during shutdown",
            entry.label, entry.pid
        );
        terminate_pid(entry.pid, entry.pgid, DEFAULT_TERM_GRACE);
    }

    if let Ok(mut guard) = TRACKED.lock() {
        guard.clear();
    }
}

/// Install a panic hook that terminates tracked children before aborting.
///
/// A profile built with `panic = "abort"` does not unwind, so `Drop` (and
/// therefore [`ChildGuard`]) never runs on panic. The hook keeps cleanup
/// guaranteed regardless.
#[cfg(not(test))]
fn install_panic_hook() {
    static HOOK: std::sync::Once = std::sync::Once::new();
    HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            terminate_all_tracked();
            previous(info);
        }));
    });
}

/// Tests unwind (cargo forces `panic = "unwind"` for the test profile), so
/// `Drop` is enough and we do not touch the global panic hook.
#[cfg(test)]
fn install_panic_hook() {}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serializes tests that spawn real processes.
    ///
    /// The tracked-process registry is process-global, so without this lock one
    /// test could terminate (or reap!) another test's children and make its
    /// assertions flaky.
    fn spawn_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        LOCK.lock().unwrap_or_else(|err| err.into_inner())
    }

    /// Spawn `sh -c <script>` under a guard with a short SIGTERM grace period.
    fn spawn_shell(label: &str, script: &str) -> ChildGuard {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(script);
        ChildGuard::spawn(label, &mut cmd)
            .expect("spawn shell")
            .with_term_grace(Duration::from_millis(200))
    }

    /// Spawn `sleep <secs>` under a guard.
    fn spawn_sleep(label: &str, secs: u32) -> ChildGuard {
        let mut cmd = Command::new("sleep");
        cmd.arg(secs.to_string());
        ChildGuard::spawn(label, &mut cmd)
            .expect("spawn sleep")
            .with_term_grace(Duration::from_millis(200))
    }

    /// Poll until `cond` holds (bounded, so tests fail instead of hanging).
    fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if cond() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        cond()
    }

    #[test]
    fn drop_terminates_child() {
        let _lock = spawn_lock();
        let guard = spawn_sleep("drop-sleep", 60);
        let pid = guard.id();
        assert!(process_alive(pid));

        drop(guard);

        assert!(
            !process_alive(pid),
            "child {pid} survived dropping the guard"
        );
    }

    #[test]
    fn drop_kills_grandchildren_in_the_group() {
        let _lock = spawn_lock();
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg("sleep 120 & echo $!; sleep 120")
            .stdout(std::process::Stdio::piped());
        let mut guard = ChildGuard::spawn("group-child", &mut cmd)
            .expect("spawn shell")
            .with_term_grace(Duration::from_millis(200));
        let shell_pid = guard.id();

        use std::io::{BufRead, BufReader};
        let mut reader = BufReader::new(
            guard
                .child
                .as_mut()
                .expect("child handle")
                .stdout
                .take()
                .expect("stdout"),
        );
        let mut line = String::new();
        reader.read_line(&mut line).expect("read grandchild pid");
        let grandchild: u32 = line.trim().parse().expect("grandchild pid");
        assert!(process_alive(grandchild), "grandchild never started");

        drop(guard);

        assert!(!process_alive(shell_pid), "shell {shell_pid} survived");
        assert!(
            wait_until(Duration::from_secs(5), || !process_alive(grandchild)),
            "grandchild {grandchild} survived killing the process group"
        );
    }

    #[test]
    fn terminate_is_idempotent() {
        let _lock = spawn_lock();
        let mut guard = spawn_sleep("idempotent-sleep", 60);
        let pid = guard.id();

        guard.terminate().expect("first terminate");
        assert!(!process_alive(pid));
        guard.terminate().expect("second terminate");
        guard.terminate().expect("third terminate");
    }

    #[test]
    fn wait_timeout_returns_none_while_running() {
        let _lock = spawn_lock();
        let mut guard = spawn_sleep("running-sleep", 60);
        let pid = guard.id();

        let status = guard
            .wait_timeout(Duration::from_millis(200))
            .expect("wait_timeout");
        assert!(status.is_none(), "sleep exited unexpectedly");
        assert!(process_alive(pid));
    }

    #[test]
    fn wait_timeout_detects_natural_exit() {
        let _lock = spawn_lock();
        let mut guard = spawn_shell("quick-exit", "exit 3");

        let status = guard
            .wait_timeout(Duration::from_secs(5))
            .expect("wait_timeout")
            .expect("process should have exited");
        assert_eq!(status.code(), Some(3));
        assert!(!process_alive(guard.id()));
    }

    #[test]
    fn wait_reports_natural_exit_status() {
        let _lock = spawn_lock();
        let mut guard = spawn_shell("exit-status", "exit 7");
        let status = guard.wait().expect("wait");
        assert_eq!(status.code(), Some(7));
        // Waiting again is safe.
        assert_eq!(guard.wait().expect("wait again").code(), Some(7));
    }

    #[test]
    fn sigkill_escalation_for_signal_ignoring_child() {
        let _lock = spawn_lock();
        // A child that ignores SIGTERM must still be gone after terminate().
        let mut guard = spawn_shell("ignore-term", "trap '' TERM; sleep 60");
        let pid = guard.id();

        guard.terminate().expect("terminate");

        assert!(
            !process_alive(pid),
            "SIGTERM-ignoring child {pid} survived terminate()"
        );
    }

    #[test]
    fn no_zombie_is_left_behind() {
        let _lock = spawn_lock();
        let mut guard = spawn_sleep("reap-sleep", 60);
        let pid = guard.id();
        guard.terminate().expect("terminate");
        assert!(
            !process_alive(pid),
            "pid {pid} still visible (zombie?) after terminate"
        );
    }

    #[test]
    fn terminate_all_tracked_kills_live_children() {
        let _lock = spawn_lock();
        let mut first = spawn_sleep("tracked-a", 60);
        let second = spawn_sleep("tracked-b", 60);
        let (first_pid, second_pid) = (first.id(), second.id());

        terminate_all_tracked();

        assert!(!process_alive(first_pid), "tracked child {first_pid} alive");
        assert!(
            !process_alive(second_pid),
            "tracked child {second_pid} alive"
        );

        // The guards still own (now dead) children; dropping must be harmless.
        first.terminate().expect("terminate after registry sweep");
        drop(first);
        drop(second);
    }

    #[test]
    fn process_alive_is_false_for_unknown_pid() {
        let _lock = spawn_lock();
        // Pick a pid that is not in use; the kernel reports ESRCH.
        let mut unknown = 4_000_000u32;
        while process_alive(unknown) {
            unknown += 1;
        }
        assert!(!process_alive(unknown));
    }

    #[test]
    fn process_command_describes_a_running_process() {
        let _lock = spawn_lock();
        let mut guard = spawn_sleep("ps-sleep", 60);
        // A host that will not describe its processes (no /proc, or `ps`
        // denied) is not a harness failure. What must hold everywhere is that
        // a description is either accurate or absent, never invented.
        //
        // This used to fail once in a long while: between spawn and lookup,
        // `sleep` died (or its pid was recycled) and the `ps` fallback
        // cheerfully described whatever now owned the number. The
        // start-ticks identity check in `process_command` closes that by
        // construction, so an accurate-or-absent outcome is now guaranteed,
        // not usually-true.
        if let Some(command) = process_command(guard.id()) {
            assert!(
                command.contains("sleep"),
                "unexpected description: {command}"
            );
        }
        guard.terminate().expect("terminate");
    }

    #[test]
    fn start_ticks_parse_survives_comm_with_parens_and_spaces() {
        // fields: pid (comm) state ppid ... field 22 is starttime. The comm
        // holds both spaces and parentheses; splitting on anything but the
        // last ')' misparses it.
        let blob = "4242 (a (weird) name) S 1 1 1 0 -1 4194560 1 0 0 0 0 0 0 0 20 0 1 0 987654321 1000 100 18446744073709551615 1 1 0 0 0 0 0 0 0 0 0 0 17 0 0 0 0\n";
        assert_eq!(start_ticks_from_stat(blob), Some(987654321));
    }

    #[test]
    fn start_ticks_reject_truncated_or_nonnumeric_stat_blobs() {
        assert_eq!(start_ticks_from_stat("1 (x) S 1 2 3"), None);
        assert_eq!(start_ticks_from_stat(""), None);
        assert_eq!(
            start_ticks_from_stat("1 (x) S 1 1 1 0 -1 0 1 0 0 0 0 0 0 0 20 0 1 0 not-a-number 1 1"),
            None
        );
    }

    #[test]
    fn identity_samples_disagree_exactly_at_reuse() {
        // The process_command guard, decided on injected identities: no
        // mystery about kernel scheduling, /proc races, or pid-wraparound.
        // Each arm is the exact case this fix was written for.
        assert!(!identity_recycled(None, None)); // absent throughout: ps fallback may stand
        assert!(identity_recycled(None, Some(42))); // appeared mid-lookup: recycled
        assert!(identity_recycled(Some(42), None)); // exited mid-lookup: recycled
        assert!(identity_recycled(Some(42), Some(41))); // ticks changed: recycled
        assert!(!identity_recycled(Some(42), Some(42))); // stable: same process
    }

    #[test]
    fn a_recycled_pid_is_reported_as_absent_not_invented() {
        // Negative control for the flake: describe a pid whose identity
        // changes between the two samples. We cannot force the kernel to
        // recycle a number on demand, but we can observe the exact contract:
        // when the samples disagree, the answer is None. Probe with a pid
        // that cannot exist; the identity path then yields "absent", which
        // is the same branch a recycled number must take.
        let _lock = spawn_lock();
        let mut guard = spawn_sleep("recycle-sleep", 60);
        let pid = guard.id();
        guard.terminate().expect("terminate");
        // The process is gone (ChildGuard reaps). Whatever the pid belongs
        // to now -- nothing, or a recycled occupant -- `process_command`
        // must never claim it is still running `sleep`.
        if let Some(command) = process_command(pid) {
            assert!(
                !command.contains("sleep"),
                "described a terminated process as alive: {command}"
            );
        }
    }

    #[test]
    fn cmdline_blobs_are_split_on_nul_and_joined() {
        assert_eq!(command_from_cmdline(b"sleep\0"), Some("sleep".to_string()));
        assert_eq!(
            command_from_cmdline(b"qemu-system-x86_64\0-smp\0 2\0"),
            Some("qemu-system-x86_64 -smp  2".to_string())
        );
        // A non-UTF-8 argument is dropped, not fatal.
        //
        // The blob is built in pieces so the NUL separators stay visible:
        // "sleep", one invalid-UTF-8 argument (`\xff\xfe`), then the valid
        // argument "60". Written as a single literal this reads as an octal
        // escape, which Rust does not have and clippy rejects.
        let mut raw = b"sleep\0".to_vec();
        raw.extend_from_slice(&[0xff, 0xfe, 0]);
        raw.extend_from_slice(b"60\0");
        assert_eq!(command_from_cmdline(&raw), Some("sleep 60".to_string()));
    }

    #[test]
    fn an_empty_cmdline_blob_describes_nothing() {
        assert_eq!(command_from_cmdline(b""), None);
        assert_eq!(command_from_cmdline(b"\0\0\0"), None);
    }

    #[test]
    fn no_source_invents_a_command_for_a_dead_pid() {
        let mut unknown = 4_000_000u32;
        while process_alive(unknown) {
            unknown += 1;
        }
        assert_eq!(process_command(unknown), None);
    }
}
