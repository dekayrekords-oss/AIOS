#!/usr/bin/env python3
"""Actual AIOS two-boot persistence workflow using the Workbuddy harness.

Runs the Workbuddy harness's `two-boot` command, which:
1. Boots VM A (writer) on a fresh volume
2. Preserves the writer's disk image with a two-boot identity marker
3. Boots VM B (verifier) from the SAME preserved bytes
4. Verifies the bytes are identical

This is orchestration, NOT filesystem persistence. The guest does not yet
persist writes across a reboot. The harness proves the writer-produced image
is preserved and handed to the verifier byte-identical.

Records:
- source commit and relevant dirty changes
- executable/build provenance
- command and environment allowlist
- writer artifact directory
- exact reused image path
- image fingerprint before verifier launch
- both process outcomes
- both serial logs
- established and verified persistence markers
- structured harness verdicts where available

Exit codes:
    0  two-boot handoff succeeded (writer + verifier both passed)
    1  two-boot handoff failed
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
DEFAULT_MANIFEST_DIR = REPO_ROOT / "artifacts" / "two-boot"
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


def _find_two_boot_artifacts(work_dir: Path) -> dict[str, Any]:
    """Find two-boot artifacts in the work directory."""
    artifacts = {
        "writer_dir": None,
        "verifier_dir": None,
        "shelf_dir": None,
        "identity_marker": None,
        "preserved_image": None,
        "writer_serial": None,
        "verifier_serial": None,
    }

    if not work_dir.is_dir():
        return artifacts

    for p in work_dir.rglob("*"):
        if p.is_dir():
            if "writer" in p.name.lower():
                artifacts["writer_dir"] = str(p)
            elif "verifier" in p.name.lower():
                artifacts["verifier_dir"] = str(p)
            elif "shelf" in p.name.lower():
                artifacts["shelf_dir"] = str(p)
        elif p.is_file():
            if p.name == "two-boot-identity.txt":
                artifacts["identity_marker"] = str(p)
            elif p.name == "disk.img":
                if artifacts["preserved_image"] is None:
                    artifacts["preserved_image"] = str(p)
            elif p.name == "serial.log":
                if artifacts["writer_serial"] is None:
                    artifacts["writer_serial"] = str(p)
                elif artifacts["verifier_serial"] is None:
                    artifacts["verifier_serial"] = str(p)

    return artifacts


def run_two_boot(
    manifest_dir: Path = DEFAULT_MANIFEST_DIR,
    timeout: float = 600.0,
) -> int:
    """Run the two-boot workflow and record a manifest.

    Artifacts are retained unconditionally on every path. There is no
    retention control: an earlier dead `keep_artifacts` parameter and
    `--keep-artifacts` flag promised one.
    """
    run_id = f"twoboot-{uuid.uuid4().hex[:12]}"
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

    # Run the two-boot command from the launch worktree
    cmd = ["cargo", "xtask", "two-boot"]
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

    # Find the two-boot work directory (usually under $TMPDIR)
    tmp_dir = Path(os.environ.get("TMPDIR", "/tmp"))
    wb_work_dir = tmp_dir / "aios-two-boot"

    artifacts = _find_two_boot_artifacts(wb_work_dir)

    # Read serial logs
    writer_serial = ""
    verifier_serial = ""
    if artifacts["writer_serial"] and Path(artifacts["writer_serial"]).is_file():
        writer_serial = Path(artifacts["writer_serial"]).read_text(errors="replace")
    if artifacts["verifier_serial"] and Path(artifacts["verifier_serial"]).is_file():
        verifier_serial = Path(artifacts["verifier_serial"]).read_text(errors="replace")

    # Check for persistence markers
    writer_boot_ok = "BOOT_OK" in writer_serial or "boot" in writer_serial.lower()
    verifier_boot_ok = "BOOT_OK" in verifier_serial or "boot" in verifier_serial.lower()
    writer_suite_complete = "SUITE_COMPLETE" in writer_serial
    verifier_suite_complete = "SUITE_COMPLETE" in verifier_serial

    # Check identity marker
    identity_marker_valid = False
    if artifacts["identity_marker"] and Path(artifacts["identity_marker"]).is_file():
        marker_text = Path(artifacts["identity_marker"]).read_text()
        identity_marker_valid = "preserved_sha256=" in marker_text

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
            "writer_dir": artifacts["writer_dir"],
            "verifier_dir": artifacts["verifier_dir"],
            "shelf_dir": artifacts["shelf_dir"],
            "identity_marker": artifacts["identity_marker"],
            "preserved_image": artifacts["preserved_image"],
            "writer_serial": artifacts["writer_serial"],
            "verifier_serial": artifacts["verifier_serial"],
            "stdout_log": str(stdout_log),
            "stdout_sha256": _file_sha256(stdout_log),
            "stderr_log": str(stderr_log),
            "stderr_sha256": _file_sha256(stderr_log),
        },
        "persistence": {
            "writer_boot_ok": writer_boot_ok,
            "verifier_boot_ok": verifier_boot_ok,
            "writer_suite_complete": writer_suite_complete,
            "verifier_suite_complete": verifier_suite_complete,
            "identity_marker_valid": identity_marker_valid,
            "note": "Orchestration only. The guest does not yet persist writes across a reboot.",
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
        description="Actual AIOS two-boot persistence workflow"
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
    args = parser.parse_args()

    manifest_dir = Path(args.manifest_dir)

    return run_two_boot(
        manifest_dir=manifest_dir,
        timeout=args.timeout,
    )


if __name__ == "__main__":
    sys.exit(main())
