#!/usr/bin/env python3
"""Journal-boundary interruption/recovery orchestration using the Workbuddy harness.

Runs the Workbuddy harness's `interrupted-write` command, which:
1. Boots the writer on a fresh writable volume
2. Watches the serial log for the sync marker
3. Terminates that owned QEMU process mid-loop
4. Preserves the interrupted volume and inspects it host-side
5. Boots a recovery verifier on the interrupted bytes
6. Collects Workbuddy-defined state assertions

This is an emulator interruption/recovery experiment. QEMU termination does
not simulate loss of acknowledged writes from physical volatile caches.

Exit codes:
    0  interrupted-write experiment succeeded
    1  interrupted-write experiment failed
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
DEFAULT_MANIFEST_DIR = REPO_ROOT / "artifacts" / "interrupted-write"
# Launch worktree for the `cargo xtask` command. It used to be Workbuddy's
# lane, so an integrated run measured that lane instead of this candidate; it
# now defaults to the checkout the script lives in. AIOS_WB_WORKTREE overrides
# for a host where the tree is elsewhere.
WB_WORKTREE = Path(os.environ.get("AIOS_WB_WORKTREE") or REPO_ROOT)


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


def _find_interrupted_write_artifacts(work_dir: Path) -> dict[str, Any]:
    """Find interrupted-write artifacts in the work directory."""
    artifacts = {
        "recovery_report": None,
        "preserved_image": None,
        "writer_serial": None,
        "verifier_serial": None,
    }

    if not work_dir.is_dir():
        return artifacts

    for p in work_dir.rglob("*"):
        if p.is_file():
            if p.name == "recovery-report.txt":
                artifacts["recovery_report"] = str(p)
            elif p.name == "interrupted.img":
                artifacts["preserved_image"] = str(p)
            elif p.name == "serial.log":
                if artifacts["writer_serial"] is None:
                    artifacts["writer_serial"] = str(p)
                elif artifacts["verifier_serial"] is None:
                    artifacts["verifier_serial"] = str(p)

    return artifacts


def run_interrupted_write(
    manifest_dir: Path = DEFAULT_MANIFEST_DIR,
    timeout: float = 600.0,
    kill_after_iterations: int = 5,
) -> int:
    """Run the interrupted-write experiment and record a manifest.

    Artifacts are retained unconditionally on every path. There is no
    retention control: an earlier dead `keep_artifacts` parameter and
    `--keep-artifacts` flag promised one.
    """
    run_id = f"interrupt-{uuid.uuid4().hex[:12]}"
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
    print(f"Run dir: {run_dir}")

    # Check the launch worktree exists
    if not WB_WORKTREE.is_dir():
        print(f"error: launch worktree not found at {WB_WORKTREE}", file=sys.stderr)
        return 2

    # Run the interrupted-write command from the launch worktree
    cmd = ["cargo", "xtask", "interrupted-write", "--kill-after", str(kill_after_iterations)]
    print(f"Command: {' '.join(cmd)} (from {WB_WORKTREE})")

    try:
        with open(stdout_log, "w") as out, open(stderr_log, "w") as err:
            proc = subprocess.run(
                cmd,
                stdout=out,
                stderr=err,
                cwd=str(WB_WORKTREE),
                timeout=timeout,
            )
        exit_status = proc.returncode
        timed_out = False
    except subprocess.TimeoutExpired:
        exit_status = -1
        timed_out = True
    except Exception as e:
        print(f"error: failed to run command: {e}", file=sys.stderr)
        return 2

    end_time = datetime.now().isoformat()
    duration_secs = time.time() - start_epoch

    # Find the interrupted-write work directory
    tmp_dir = Path(os.environ.get("TMPDIR", "/tmp"))
    wb_work_dir = tmp_dir / "aios-interrupted-write"

    artifacts = _find_interrupted_write_artifacts(wb_work_dir)

    # Read recovery report
    recovery_report = {}
    if artifacts["recovery_report"] and Path(artifacts["recovery_report"]).is_file():
        report_text = Path(artifacts["recovery_report"]).read_text(errors="replace")
        for line in report_text.lines():
            if "=" in line and not line.startswith("#"):
                key, value = line.split("=", 1)
                recovery_report[key.strip()] = value.strip()

    # Read serial logs
    writer_serial = ""
    verifier_serial = ""
    if artifacts["writer_serial"] and Path(artifacts["writer_serial"]).is_file():
        writer_serial = Path(artifacts["writer_serial"]).read_text(errors="replace")
    if artifacts["verifier_serial"] and Path(artifacts["verifier_serial"]).is_file():
        verifier_serial = Path(artifacts["verifier_serial"]).read_text(errors="replace")

    # Check for interruption markers
    sync_marker = ": write_slowly iter="
    done_marker = ": write_slowly done and closed (flushed)"
    failed_marker = ": write_slowly failed at iter="

    writer_reached_sync = sync_marker in writer_serial
    writer_completed_cleanly = done_marker in writer_serial
    writer_failed_early = failed_marker in writer_serial

    verifier_boot_ok = "BOOT_OK" in verifier_serial or "boot" in verifier_serial.lower()
    verifier_suite_complete = "SUITE_COMPLETE" in verifier_serial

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
            "argv": cmd,
            "worktree": str(WB_WORKTREE),
            "branch": _worktree_branch(),
            "kill_after_iterations": kill_after_iterations,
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
            "timed_out": timed_out,
        },
        "artifacts": {
            "run_dir": str(run_dir),
            "recovery_report": artifacts["recovery_report"],
            "preserved_image": artifacts["preserved_image"],
            "writer_serial": artifacts["writer_serial"],
            "verifier_serial": artifacts["verifier_serial"],
            "stdout_log": str(stdout_log),
            "stdout_sha256": _file_sha256(stdout_log),
            "stderr_log": str(stderr_log),
            "stderr_sha256": _file_sha256(stderr_log),
        },
        "interruption": {
            "writer_reached_sync": writer_reached_sync,
            "writer_completed_cleanly": writer_completed_cleanly,
            "writer_failed_early": writer_failed_early,
            "verifier_boot_ok": verifier_boot_ok,
            "verifier_suite_complete": verifier_suite_complete,
            "recovery_outcome": recovery_report.get("outcome", "unknown"),
            "verified_content_extent": recovery_report.get("verified_content_extent", "0"),
            "filesystem_recoverable": recovery_report.get("filesystem_recoverable", "false"),
            "note": "Emulator interruption/recovery experiment. QEMU termination does not simulate loss of acknowledged writes from physical volatile caches.",
        },
    }

    manifest_path = run_dir / "manifest.json"
    manifest_path.write_text(json.dumps(manifest, indent=2) + "\n")

    print(f"Exit status: {exit_status}")
    print(f"Duration: {duration_secs:.1f}s")
    print(f"Manifest: {manifest_path}")

    if exit_status == 0:
        return 0
    return 1


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Journal-boundary interruption/recovery orchestration"
    )
    parser.add_argument(
        "--manifest-dir",
        default=str(DEFAULT_MANIFEST_DIR),
        help=f"Directory for run manifests (default: {DEFAULT_MANIFEST_DIR})",
    )
    parser.add_argument(
        "--timeout",
        type=float,
        default=600.0,
        help="Timeout in seconds (default: 600)",
    )
    parser.add_argument(
        "--kill-after",
        type=int,
        default=5,
        help="Kill after N iterations (default: 5)",
    )
    args = parser.parse_args()

    manifest_dir = Path(args.manifest_dir)

    return run_interrupted_write(
        manifest_dir=manifest_dir,
        timeout=args.timeout,
        kill_after_iterations=args.kill_after,
    )


if __name__ == "__main__":
    sys.exit(main())
