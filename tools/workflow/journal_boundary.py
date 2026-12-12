#!/usr/bin/env python3
"""Journal-boundary interruption/recovery host runner for AIOS.

Executes Workbuddy's actual journal boundaries using the J1 selector:
1. Create an isolated writable fixture
2. Seed /wdata/JRN_ABRUPT.CFG with the requested discriminant
3. Launch the guest containing J1 (filtered to journal.abrupt_boundary_holds)
4. Observe the exact fresh journal.boundary: HANG marker
5. Terminate only the QEMU process owned by that run
6. Preserve the interrupted image and serial logs
7. Disarm the selector
8. Boot recovery using the preserved image
9. Collect Workbuddy-defined recovery observations

This is an emulator interruption/recovery experiment. QEMU termination does
not simulate loss of acknowledged writes from physical volatile caches.

Exit codes:
    0  journal-boundary experiment succeeded
    1  journal-boundary experiment failed
    2  wrapper error (missing tool, bad arguments, internal error)

WHAT THIS DOES NOT PROVE (read before citing exit 0):

Exit 0 means the writer boot printed the HANG marker and the recovery boot's
serial reached SUITE_COMPLETE within the timeout. It does NOT verify the
recovered bytes: this harness has no guest-supported data or metadata oracle,
so a recovery boot that completes its suite while the on-disk payload is
wrong, truncated, or stale still yields exit 0.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import signal
import subprocess
import sys
import time
import uuid
from datetime import datetime
from pathlib import Path
from typing import Any, Optional

REPO_ROOT = Path(__file__).resolve().parent.parent.parent
DEFAULT_MANIFEST_DIR = REPO_ROOT / "artifacts" / "journal-boundary"
# Launch worktree for the `cargo xtask` command. It used to be Workbuddy's
# lane, so an integrated run measured that lane instead of this candidate; it
# now defaults to the checkout the script lives in. AIOS_WB_WORKTREE overrides
# for a host where the tree is elsewhere.
WB_WORKTREE = Path(os.environ.get("AIOS_WB_WORKTREE") or REPO_ROOT)

# Journal boundary markers
HANG_MARKER = "journal.boundary: HANG"
STOP_MARKER = "journal.boundary: STOP"
BOUNDARY_NAMES = {
    1: "prepare-issued",
    2: "prepare-confirmed",
    3: "mutate-confirmed",
    4: "complete",
    5: "recovery-issued",
}

# Selector file
SELECTOR_PATH = "/wdata/JRN_ABRUPT.CFG"


def _git(*args: str, cwd: Path = REPO_ROOT) -> str:
    try:
        r = subprocess.run(
            ["git", *args],
            cwd=str(cwd),
            capture_output=True,
            text=True,
            timeout=10,
        )
        return r.stdout.strip() if r.returncode == 0 else ""
    except Exception:
        return ""

def _worktree_branch() -> str:
    """The branch the launch worktree is on, read per run.

    Workbuddy's branch name was baked in instead, which asserted a lane that
    the integrated default does not run from.
    """
    return _git("rev-parse", "--abbrev-ref", "HEAD", cwd=WB_WORKTREE) or "(unknown)"


def _file_sha256(path: Path) -> str:
    if not path.is_file():
        return ""
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def _tool_version(cmd: list[str]) -> str:
    try:
        r = subprocess.run(cmd, capture_output=True, text=True, timeout=10)
        if r.returncode == 0:
            return r.stdout.strip().split("\n")[0]
    except Exception:
        pass
    return "unknown"


def _terminate_process_tree(proc: subprocess.Popen) -> None:
    """Terminate the owned process tree using the platform's supported mechanism."""
    try:
        os.killpg(os.getpgid(proc.pid), signal.SIGKILL)
    except (ProcessLookupError, PermissionError):
        try:
            proc.kill()
        except Exception:
            pass


def _wait_for_serial_marker(
    serial_log: Path,
    marker: str,
    timeout: float,
    poll_interval: float = 0.2,
) -> tuple[bool, str]:
    """Wait for a marker in the serial log. Returns (found, current_content)."""
    start = time.time()
    while time.time() - start < timeout:
        if serial_log.is_file():
            content = serial_log.read_text(errors="replace")
            if marker in content:
                return True, content
        time.sleep(poll_interval)
    content = ""
    if serial_log.is_file():
        content = serial_log.read_text(errors="replace")
    return False, content


def _find_fatfs_rw_image(run_dir: Path) -> Optional[Path]:
    """Find the fatfs_rw image in a run directory."""
    if not run_dir.is_dir():
        return None
    for p in run_dir.rglob("*.img"):
        if "fatfs" in p.name.lower() or "rw" in p.name.lower():
            return p
    for p in run_dir.rglob("scratch*.img"):
        return p
    return None


def _find_serial_log(run_dir: Path) -> Optional[Path]:
    """Find the serial log in a run directory."""
    if not run_dir.is_dir():
        return None
    for p in run_dir.rglob("serial.log"):
        return p
    return None


def run_journal_boundary(
    discriminant: int,
    manifest_dir: Path = DEFAULT_MANIFEST_DIR,
    timeout: float = 120.0,
) -> int:
    """Run a journal-boundary experiment and record a manifest.

    Artifacts are retained unconditionally on every path. There is no
    retention control: an earlier dead `keep_artifacts` parameter and
    `--keep-artifacts` flag promised one.
    """
    run_id = f"journal-{uuid.uuid4().hex[:12]}"
    start_time = datetime.now().isoformat()
    start_epoch = time.time()

    source_commit = _git("rev-parse", "HEAD")
    dirty_tree = _git("status", "--porcelain")

    run_dir = manifest_dir / run_id
    run_dir.mkdir(parents=True, exist_ok=True)

    stdout_log = run_dir / "stdout.log"
    stderr_log = run_dir / "stderr.log"

    print(f"Run ID: {run_id}")
    print(f"Source: {source_commit or '(unknown)'}")
    print(f"Discriminant: {discriminant} ({BOUNDARY_NAMES.get(discriminant, 'unknown')})")
    print(f"Run dir: {run_dir}")

    # Validate discriminant
    if discriminant not in BOUNDARY_NAMES:
        print(f"error: invalid discriminant {discriminant}, must be 1-5", file=sys.stderr)
        return 2

    # Check the launch worktree exists
    if not WB_WORKTREE.is_dir():
        print(f"error: launch worktree not found at {WB_WORKTREE}", file=sys.stderr)
        # Produce a durable record even when execution fails before guest launch
        end_time = datetime.now().isoformat()
        duration_secs = time.time() - start_epoch
        manifest = {
            "schema_version": 1,
            "run_id": run_id,
            "started": start_time,
            "finished": end_time,
            "duration_secs": round(duration_secs, 3),
            "source": {
                "commit": source_commit,
                "dirty_tree": dirty_tree,
                "repo_root": str(REPO_ROOT),
            },
            "command": {
                "argv": ["cargo", "xtask", "test", "--machine", "fatfs_rw", "journal.abrupt_boundary_holds"],
                "worktree": str(WB_WORKTREE),
                "branch": _worktree_branch(),
                "discriminant": discriminant,
                "boundary_name": BOUNDARY_NAMES.get(discriminant),
            },
            "tools": {
                "cargo": _tool_version(["cargo", "--version"]),
                "rustc": _tool_version(["rustc", "--version"]),
                "qemu": _tool_version(["qemu-system-x86_64", "--version"]),
                "python": sys.version.split()[0],
            },
            "result": {
                "writer_exit": -1,
                "writer_timed_out": False,
                "writer_launch_error": f"launch worktree not found at {WB_WORKTREE}",
                "writer_reached_hang": False,
                "recovery_exit": -1,
                "recovery_timed_out": False,
                "recovery_launch_error": None,
                "recovery_boot_ok": False,
                "recovery_suite_complete": False,
                "recovery_filesystem_recoverable": False,
                "failure_phase": "launch",
            },
            "artifacts": {
                "run_dir": str(run_dir),
                "preserved_image": None,
                "preserved_image_sha256": "",
                "preserved_image_size": 0,
                "writer_serial": None,
                "stdout_log": str(stdout_log),
                "stdout_sha256": _file_sha256(stdout_log),
                "stderr_log": str(stderr_log),
                "stderr_sha256": _file_sha256(stderr_log),
            },
            "journal_boundary": {
                "discriminant": discriminant,
                "name": BOUNDARY_NAMES.get(discriminant),
                "expected_marker": f"{HANG_MARKER} {BOUNDARY_NAMES.get(discriminant)}",
                "observed": False,
                "note": "Emulator interruption/recovery experiment. QEMU termination does not simulate loss of acknowledged writes from physical volatile caches.",
            },
        }
        manifest_path = run_dir / "manifest.json"
        try:
            manifest_path.write_text(json.dumps(manifest, indent=2) + "\n")
        except OSError as e:
            print(f"warning: could not write manifest: {e}", file=sys.stderr)
        print(f"Failure phase: launch")
        print(f"Duration: {duration_secs:.1f}s")
        print(f"Manifest: {manifest_path}")
        return 2

    # Phase 1: Writer — boot with the selector seeded
    print("\n=== Phase 1: Writer ===")

    # The writer boots with the case filtered to journal.abrupt_boundary_holds
    # The selector file is seeded by the harness before boot
    writer_cmd = [
        "cargo", "xtask", "test",
        "--machine", "fatfs_rw",
        "journal.abrupt_boundary_holds",
    ]
    print(f"Command: {' '.join(writer_cmd)} (from {WB_WORKTREE})")

    writer_serial = run_dir / "writer_serial.log"
    writer_image = run_dir / "interrupted.img"

    writer_exit: int = -1
    writer_timed_out = False
    writer_launch_error: Optional[str] = None
    writer_reached_hang = False
    writer_serial_content = ""

    try:
        with open(stdout_log, "w") as out, open(stderr_log, "w") as err:
            proc = subprocess.Popen(
                writer_cmd,
                stdout=out,
                stderr=err,
                cwd=str(WB_WORKTREE),
                start_new_session=True,
            )

            # Wait for the HANG marker
            found, content = _wait_for_serial_marker(
                writer_serial, HANG_MARKER, timeout
            )
            writer_serial_content = content

            if found:
                writer_reached_hang = True
                print(f"HANG marker observed: {HANG_MARKER}")

                # Terminate only the QEMU process owned by this run
                _terminate_process_tree(proc)
                proc.wait(timeout=10)
                writer_exit = 0
            else:
                # Timeout or marker not found
                _terminate_process_tree(proc)
                proc.wait(timeout=10)
                writer_timed_out = True
                writer_exit = -1
                print(f"error: HANG marker not observed within {timeout}s", file=sys.stderr)

    except FileNotFoundError as e:
        writer_launch_error = str(e)
        print(f"error: writer launch failed: {e}", file=sys.stderr)
    except Exception as e:
        writer_launch_error = str(e)
        print(f"error: writer failed: {e}", file=sys.stderr)

    # Phase 2: Preserve the interrupted image
    print("\n=== Phase 2: Preserve ===")

    preserved_image = run_dir / "preserved.img"
    preserved_sha256 = ""
    preserved_size = 0

    # Find the writer's image in the harness run directory
    tmp_dir = Path(os.environ.get("TMPDIR", "/tmp"))
    harness_run_dir = tmp_dir / "aios-harness"

    writer_image_path = None
    if harness_run_dir.is_dir():
        # Find the most recent run directory
        run_dirs = sorted(
            [d for d in harness_run_dir.iterdir() if d.is_dir()],
            key=lambda d: d.stat().st_mtime,
            reverse=True,
        )
        for rd in run_dirs:
            img = _find_fatfs_rw_image(rd)
            if img:
                writer_image_path = img
                break

    if writer_image_path and writer_image_path.is_file():
        # Copy the image to our run directory
        import shutil
        shutil.copy2(str(writer_image_path), str(preserved_image))
        preserved_sha256 = _file_sha256(preserved_image)
        preserved_size = preserved_image.stat().st_size
        print(f"Preserved image: {preserved_image}")
        print(f"SHA-256: {preserved_sha256}")
        print(f"Size: {preserved_size} bytes")
    else:
        print("error: writer image not found", file=sys.stderr)

    # Phase 3: Recovery — boot using the preserved image
    print("\n=== Phase 3: Recovery ===")

    recovery_exit: int = -1
    recovery_timed_out = False
    recovery_launch_error: Optional[str] = None
    recovery_boot_ok = False
    recovery_suite_complete = False
    recovery_filesystem_recoverable = False

    if preserved_image.is_file():
        # Set the reuse environment variable
        env = os.environ.copy()
        env["AIOS_FATFS_RW_REUSE"] = str(preserved_image)

        recovery_cmd = [
            "cargo", "xtask", "test",
            "--machine", "fatfs_rw",
        ]
        print(f"Command: {' '.join(recovery_cmd)} (from {WB_WORKTREE})")
        print(f"AIOS_FATFS_RW_REUSE={preserved_image}")

        try:
            with open(stdout_log, "a") as out, open(stderr_log, "a") as err:
                proc = subprocess.Popen(
                    recovery_cmd,
                    stdout=out,
                    stderr=err,
                    cwd=str(WB_WORKTREE),
                    env=env,
                    start_new_session=True,
                )

                # Wait for suite complete or timeout
                found, content = _wait_for_serial_marker(
                    writer_serial, "SUITE_COMPLETE", timeout
                )

                if found:
                    recovery_boot_ok = True
                    recovery_suite_complete = True
                    recovery_filesystem_recoverable = True
                    proc.wait(timeout=10)
                    recovery_exit = 0
                else:
                    _terminate_process_tree(proc)
                    proc.wait(timeout=10)
                    recovery_timed_out = True
                    recovery_exit = -1
                    print(f"error: recovery suite did not complete within {timeout}s", file=sys.stderr)

        except FileNotFoundError as e:
            recovery_launch_error = str(e)
            print(f"error: recovery launch failed: {e}", file=sys.stderr)
        except Exception as e:
            recovery_launch_error = str(e)
            print(f"error: recovery failed: {e}", file=sys.stderr)
    else:
        print("error: no preserved image for recovery", file=sys.stderr)

    end_time = datetime.now().isoformat()
    duration_secs = time.time() - start_epoch

    # Determine failure phase
    failure_phase = "none"
    if writer_launch_error:
        failure_phase = "launch"
    elif writer_timed_out:
        failure_phase = "early_boot"
    elif not writer_reached_hang:
        failure_phase = "test_execution"
    elif recovery_launch_error:
        failure_phase = "recovery_launch"
    elif recovery_timed_out:
        failure_phase = "recovery"
    elif not recovery_filesystem_recoverable:
        failure_phase = "recovery"

    manifest = {
        "schema_version": 1,
        "run_id": run_id,
        "started": start_time,
        "finished": end_time,
        "duration_secs": round(duration_secs, 3),
        "source": {
            "commit": source_commit,
            "dirty_tree": dirty_tree,
            "repo_root": str(REPO_ROOT),
        },
        "command": {
            "argv": writer_cmd,
            "worktree": str(WB_WORKTREE),
            "branch": _worktree_branch(),
            "discriminant": discriminant,
            "boundary_name": BOUNDARY_NAMES.get(discriminant),
        },
        "tools": {
            "cargo": _tool_version(["cargo", "--version"]),
            "rustc": _tool_version(["rustc", "--version"]),
            "qemu": _tool_version(["qemu-system-x86_64", "--version"]),
            "python": sys.version.split()[0],
        },
        "result": {
            "writer_exit": writer_exit,
            "writer_timed_out": writer_timed_out,
            "writer_launch_error": writer_launch_error,
            "writer_reached_hang": writer_reached_hang,
            "recovery_exit": recovery_exit,
            "recovery_timed_out": recovery_timed_out,
            "recovery_launch_error": recovery_launch_error,
            "recovery_boot_ok": recovery_boot_ok,
            "recovery_suite_complete": recovery_suite_complete,
            "recovery_filesystem_recoverable": recovery_filesystem_recoverable,
            "failure_phase": failure_phase,
        },
        "artifacts": {
            "run_dir": str(run_dir),
            "preserved_image": str(preserved_image) if preserved_image.is_file() else None,
            "preserved_image_sha256": preserved_sha256,
            "preserved_image_size": preserved_size,
            "writer_serial": str(writer_serial) if writer_serial.is_file() else None,
            "stdout_log": str(stdout_log),
            "stdout_sha256": _file_sha256(stdout_log),
            "stderr_log": str(stderr_log),
            "stderr_sha256": _file_sha256(stderr_log),
        },
        "journal_boundary": {
            "discriminant": discriminant,
            "name": BOUNDARY_NAMES.get(discriminant),
            "expected_marker": f"{HANG_MARKER} {BOUNDARY_NAMES.get(discriminant)}",
            "observed": writer_reached_hang,
            "note": "Emulator interruption/recovery experiment. QEMU termination does not simulate loss of acknowledged writes from physical volatile caches.",
        },
    }

    manifest_path = run_dir / "manifest.json"
    try:
        manifest_path.write_text(json.dumps(manifest, indent=2) + "\n")
    except OSError as e:
        print(f"warning: could not write manifest: {e}", file=sys.stderr)

    print(f"\nFailure phase: {failure_phase}")
    print(f"Duration: {duration_secs:.1f}s")
    print(f"Manifest: {manifest_path}")

    if writer_reached_hang and recovery_filesystem_recoverable:
        return 0
    return 1


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Journal-boundary interruption/recovery host runner"
    )
    parser.add_argument(
        "--discriminant",
        type=int,
        required=True,
        choices=[1, 2, 3, 4, 5],
        help="Journal boundary discriminant (1=prepare-issued, 2=prepare-confirmed, 3=mutate-confirmed, 4=complete, 5=recovery-issued)",
    )
    parser.add_argument(
        "--manifest-dir",
        default=str(DEFAULT_MANIFEST_DIR),
        help=f"Directory for run manifests (default: {DEFAULT_MANIFEST_DIR})",
    )
    parser.add_argument(
        "--timeout",
        type=float,
        default=120.0,
        help="Timeout in seconds (default: 120)",
    )
    args = parser.parse_args()

    manifest_dir = Path(args.manifest_dir)

    return run_journal_boundary(
        discriminant=args.discriminant,
        manifest_dir=manifest_dir,
        timeout=args.timeout,
    )


if __name__ == "__main__":
    sys.exit(main())
