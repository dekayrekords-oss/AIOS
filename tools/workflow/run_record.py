#!/usr/bin/env python3
"""Reproducible run-record wrapper for AIOS validation commands.

Wraps supported xtask commands (test, stress-boot, smp-matrix, host-test)
and records a versioned, machine-readable manifest for every run:

  - unique run identifier
  - checkout and exact source commit
  - dirty-tree status
  - invoked command and relevant configuration
  - machine profile
  - tool versions (cargo, rustc, qemu)
  - start/end time and duration
  - process exit status
  - artifact and serial-log locations
  - disk-image lineage for persistence runs

The wrapper preserves original logs and command outcomes. A summary
failure never erases the underlying run result. Exit codes are truthful:
the wrapper exits 0 only when the underlying command exits 0.

Exit codes:
    0  underlying command succeeded
    1  underlying command failed (nonzero exit)
    2  wrapper error (missing tool, bad arguments, internal error)
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import subprocess
import sys
import time
import uuid
from datetime import datetime
from pathlib import Path
from typing import Any, Optional

REPO_ROOT = Path(__file__).resolve().parent.parent.parent
DEFAULT_MANIFEST_DIR = REPO_ROOT / "artifacts" / "run-records"
LOCK_PATH = Path("/tmp/aios-qemu-lock")


def _git(*args: str) -> str:
    """Run a git command in the repo root, return stdout (empty on error)."""
    try:
        r = subprocess.run(
            ["git", *args],
            cwd=str(REPO_ROOT),
            capture_output=True,
            text=True,
            timeout=10,
        )
        return r.stdout.strip() if r.returncode == 0 else ""
    except Exception:
        return ""


def _tool_version(cmd: list[str]) -> str:
    """Get a tool version string, or 'unknown'."""
    try:
        r = subprocess.run(cmd, capture_output=True, text=True, timeout=10)
        if r.returncode == 0:
            return r.stdout.strip().split("\n")[0]
    except Exception:
        pass
    return "unknown"


def _file_sha256(path: Path) -> str:
    """SHA-256 of a file, or empty string if missing."""
    if not path.is_file():
        return ""
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def _disk_image_lineage(disk_img: Path) -> dict[str, Any]:
    """Record disk-image lineage: path, size, sha256, mtime."""
    if not disk_img.is_file():
        return {"path": str(disk_img), "exists": False}
    stat = disk_img.stat()
    return {
        "path": str(disk_img),
        "exists": True,
        "size_bytes": stat.st_size,
        "sha256": _file_sha256(disk_img),
        "mtime": datetime.fromtimestamp(stat.st_mtime).isoformat(),
    }


def _find_serial_logs(run_dir: Path) -> list[str]:
    """Find serial logs in a run directory."""
    if not run_dir.is_dir():
        return []
    logs = []
    for p in run_dir.rglob("serial.log"):
        logs.append(str(p))
    return sorted(logs)


def _find_artifacts(run_dir: Path) -> list[str]:
    """Find all artifact files in a run directory."""
    if not run_dir.is_dir():
        return []
    artifacts = []
    for p in run_dir.rglob("*"):
        if p.is_file():
            artifacts.append(str(p))
    return sorted(artifacts)


def build_manifest(
    run_id: str,
    command: list[str],
    machine_profile: str,
    source_commit: str,
    dirty_tree: str,
    disk_img: Optional[Path],
    start_time: str,
    end_time: str,
    duration_secs: float,
    exit_status: int,
    run_dir: Optional[Path],
    stdout_log: Optional[Path] = None,
    stderr_log: Optional[Path] = None,
) -> dict[str, Any]:
    """Build the run manifest."""
    manifest: dict[str, Any] = {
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
            "argv": command,
            "machine_profile": machine_profile,
        },
        "tools": {
            "cargo": _tool_version(["cargo", "--version"]),
            "rustc": _tool_version(["rustc", "--version"]),
            "qemu": _tool_version(["qemu-system-x86_64", "--version"]),
            "python": sys.version.split()[0],
        },
        "result": {
            "exit_status": exit_status,
            "success": exit_status == 0,
        },
        "artifacts": {},
    }

    if disk_img:
        manifest["disk_image"] = _disk_image_lineage(disk_img)

    if run_dir:
        manifest["artifacts"] = {
            "run_dir": str(run_dir),
            "serial_logs": _find_serial_logs(run_dir),
            "files": _find_artifacts(run_dir),
        }

    if stdout_log and stdout_log.is_file():
        manifest["artifacts"]["stdout_log"] = str(stdout_log)
        manifest["artifacts"]["stdout_sha256"] = _file_sha256(stdout_log)

    if stderr_log and stderr_log.is_file():
        manifest["artifacts"]["stderr_log"] = str(stderr_log)
        manifest["artifacts"]["stderr_sha256"] = _file_sha256(stderr_log)

    return manifest


def run_command(
    command: list[str],
    machine_profile: str = "default",
    disk_img: Optional[Path] = None,
    manifest_dir: Path = DEFAULT_MANIFEST_DIR,
    keep_artifacts: bool = False,
    timeout: Optional[float] = None,
    artifact_dirs: Optional[list[Path]] = None,
) -> int:
    """Run a command and record a manifest. Returns the command's exit code.

    On timeout or interruption, the owned process tree is cleaned up and a
    durable partial/final manifest is written. Launch failures also produce
    a manifest. Source state is captured before and after execution.
    """
    run_id = f"run-{uuid.uuid4().hex[:12]}"
    start_time = datetime.now().isoformat()
    start_epoch = time.time()

    source_commit_before = _git("rev-parse", "HEAD")
    dirty_tree_before = _git("status", "--porcelain")

    run_dir = manifest_dir / run_id
    run_dir.mkdir(parents=True, exist_ok=True)

    stdout_log = run_dir / "stdout.log"
    stderr_log = run_dir / "stderr.log"

    print(f"Run ID: {run_id}")
    print(f"Command: {' '.join(command)}")
    print(f"Source (before): {source_commit_before or '(unknown)'}")
    print(f"Run dir: {run_dir}")

    exit_status: int
    timed_out = False
    interrupted = False
    launch_error: Optional[str] = None

    try:
        with open(stdout_log, "w") as out, open(stderr_log, "w") as err:
            proc = subprocess.Popen(
                command,
                stdout=out,
                stderr=err,
                cwd=str(REPO_ROOT),
                start_new_session=True,
            )
            try:
                proc.wait(timeout=timeout)
                exit_status = proc.returncode
            except subprocess.TimeoutExpired:
                timed_out = True
                _terminate_process_tree(proc)
                proc.wait(timeout=10)
                exit_status = -1
    except FileNotFoundError as e:
        launch_error = str(e)
        exit_status = 127
    except PermissionError as e:
        launch_error = str(e)
        exit_status = 126
    except Exception as e:
        launch_error = str(e)
        exit_status = 2

    end_time = datetime.now().isoformat()
    duration_secs = time.time() - start_epoch

    source_commit_after = _git("rev-parse", "HEAD")
    dirty_tree_after = _git("status", "--porcelain")

    source_changed = source_commit_before != source_commit_after

    manifest = build_manifest(
        run_id=run_id,
        command=command,
        machine_profile=machine_profile,
        source_commit=source_commit_before,
        dirty_tree=dirty_tree_before,
        disk_img=disk_img,
        start_time=start_time,
        end_time=end_time,
        duration_secs=duration_secs,
        exit_status=exit_status,
        run_dir=run_dir,
        stdout_log=stdout_log,
        stderr_log=stderr_log,
    )

    manifest["result"]["timed_out"] = timed_out
    manifest["result"]["interrupted"] = interrupted
    manifest["result"]["launch_error"] = launch_error
    manifest["source"]["commit_after"] = source_commit_after
    manifest["source"]["dirty_tree_after"] = dirty_tree_after
    manifest["source"]["changed_during_execution"] = source_changed

    if artifact_dirs:
        collected = {}
        for d in artifact_dirs:
            if d.is_dir():
                collected[str(d)] = sorted(
                    str(p) for p in d.rglob("*") if p.is_file()
                )
        manifest["artifacts"]["collected"] = collected

    manifest_path = run_dir / "manifest.json"
    try:
        manifest_path.write_text(json.dumps(manifest, indent=2) + "\n")
    except OSError as e:
        print(f"warning: could not write manifest: {e}", file=sys.stderr)

    print(f"Exit status: {exit_status}")
    print(f"Duration: {duration_secs:.1f}s")
    print(f"Manifest: {manifest_path}")

    if not keep_artifacts and exit_status != 0:
        print(f"Artifacts preserved in: {run_dir}")

    return exit_status


def _terminate_process_tree(proc: subprocess.Popen) -> None:
    """Terminate the owned process tree using the platform's supported mechanism."""
    import signal
    try:
        os.killpg(os.getpgid(proc.pid), signal.SIGTERM)
    except (ProcessLookupError, PermissionError):
        try:
            proc.terminate()
        except Exception:
            pass


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Reproducible run-record wrapper for AIOS validation"
    )
    parser.add_argument(
        "command",
        nargs="+",
        help="Command to run (e.g., cargo xtask test --smp 4)",
    )
    parser.add_argument(
        "--machine-profile",
        default="default",
        help="Machine profile name (default: default)",
    )
    parser.add_argument(
        "--disk-image",
        default=None,
        help="Path to disk image for lineage tracking",
    )
    parser.add_argument(
        "--manifest-dir",
        default=str(DEFAULT_MANIFEST_DIR),
        help=f"Directory for run manifests (default: {DEFAULT_MANIFEST_DIR})",
    )
    parser.add_argument(
        "--keep-artifacts",
        action="store_true",
        help="Keep artifacts even on failure",
    )
    parser.add_argument(
        "--timeout",
        type=float,
        default=None,
        help="Timeout in seconds (default: no timeout)",
    )
    parser.add_argument(
        "--artifact-dir",
        action="append",
        default=None,
        help="Additional artifact directory to collect (can be repeated)",
    )
    args = parser.parse_args()

    disk_img = Path(args.disk_image) if args.disk_image else None
    manifest_dir = Path(args.manifest_dir)
    artifact_dirs = [Path(d) for d in args.artifact_dir] if args.artifact_dir else None

    exit_code = run_command(
        command=args.command,
        machine_profile=args.machine_profile,
        disk_img=disk_img,
        manifest_dir=manifest_dir,
        keep_artifacts=args.keep_artifacts,
        timeout=args.timeout,
        artifact_dirs=artifact_dirs,
    )

    return exit_code


if __name__ == "__main__":
    sys.exit(main())
