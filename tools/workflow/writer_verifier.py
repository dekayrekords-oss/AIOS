#!/usr/bin/env python3
"""Host file round trip labelled NOT AIOS persistence.

Creates a zero-filled host file with `dd`, writes a fixed host-side byte
string into it, reads the bytes back with `dd` and a host `read()`, and
records image lineage and both phases independently.

This is a HOST-side exercise. It is NOT AIOS persistence and must never be
cited as such: it does not boot AIOS, it does not go through the storage
crates, it does not create or mount a FAT32 filesystem, and the guest never
sees the bytes. An earlier docstring here claimed the storage crates'
host-test infrastructure, FAT32 creation and mounting. The manifest carries
a `note` field saying the same, and that field is the authoritative label.

For guest-side persistence evidence, see the guest battery's `persist.*`
cases and the journal-abrupt selector regime (`kernel/src/ipctest.rs` /
`tools/workflow/journal_boundary.py`), neither of which this script touches.

Exit codes:
    0  both phases succeeded AND the read-back bytes matched
    1  writer failed, verifier failed, or the read-back bytes did not match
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
DEFAULT_OUTPUT_DIR = REPO_ROOT / "artifacts" / "persistence"
DISK_IMAGE_SIZE_MB = 16
TEST_FILE_NAME = "persistence_test.txt"
TEST_FILE_CONTENT = "AIOS persistence test\n"


def _git(*args: str) -> str:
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


def _file_sha256(path: Path) -> str:
    if not path.is_file():
        return ""
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def _run_phase(
    name: str,
    command: list[str],
    run_dir: Path,
    timeout: float = 120.0,
) -> dict[str, Any]:
    """Run a single phase (writer or verifier) and return its result."""
    phase_dir = run_dir / name
    phase_dir.mkdir(parents=True, exist_ok=True)

    stdout_log = phase_dir / "stdout.log"
    stderr_log = phase_dir / "stderr.log"

    start_time = datetime.now().isoformat()
    start_epoch = time.time()

    try:
        with open(stdout_log, "w") as out, open(stderr_log, "w") as err:
            proc = subprocess.run(
                command,
                stdout=out,
                stderr=err,
                cwd=str(REPO_ROOT),
                timeout=timeout,
            )
        exit_status = proc.returncode
        timed_out = False
    except subprocess.TimeoutExpired:
        exit_status = -1
        timed_out = True
    except Exception as e:
        print(f"error: {name} failed to run: {e}", file=sys.stderr)
        return {
            "name": name,
            "success": False,
            "exit_status": -1,
            "error": str(e),
            "duration_secs": 0,
        }

    end_time = datetime.now().isoformat()
    duration_secs = time.time() - start_epoch

    return {
        "name": name,
        "success": exit_status == 0,
        "exit_status": exit_status,
        "timed_out": timed_out,
        "started": start_time,
        "finished": end_time,
        "duration_secs": round(duration_secs, 3),
        "command": command,
        "stdout_log": str(stdout_log),
        "stderr_log": str(stderr_log),
        "stdout_sha256": _file_sha256(stdout_log),
        "stderr_sha256": _file_sha256(stderr_log),
    }


def run_writer_verifier(
    output_dir: Path = DEFAULT_OUTPUT_DIR,
    disk_image_size_mb: int = DISK_IMAGE_SIZE_MB,
    keep_artifacts: bool = False,
) -> int:
    """Run the writer/verifier sequence and record results."""
    run_id = f"persist-{uuid.uuid4().hex[:12]}"
    run_dir = output_dir / run_id
    run_dir.mkdir(parents=True, exist_ok=True)

    disk_image = run_dir / "test_disk.img"

    source_commit = _git("rev-parse", "HEAD")
    dirty_tree = _git("status", "--porcelain")

    print(f"Run ID: {run_id}")
    print(f"Source: {source_commit or '(unknown)'}")
    print(f"Disk image: {disk_image}")
    print(f"Disk image size: {disk_image_size_mb} MB")

    # Phase 1: Writer
    # Create a disk image and write data to it using dd
    print("\n=== Phase 1: Writer ===")
    writer_cmd = [
        "dd",
        f"if=/dev/zero",
        f"of={disk_image}",
        "bs=1M",
        f"count={disk_image_size_mb}",
    ]
    writer_result = _run_phase("writer", writer_cmd, run_dir)
    print(f"Writer exit: {writer_result['exit_status']}")

    if writer_result["success"] and disk_image.exists():
        test_data = TEST_FILE_CONTENT.encode()
        with open(disk_image, "r+b") as f:
            f.write(test_data)
        print(f"Wrote {len(test_data)} bytes to disk image")
    elif writer_result["success"] and not disk_image.exists():
        print("Writer succeeded but disk image was not created")
        writer_result["success"] = False

    # Phase 2: Verifier
    # Read the data back from the SAME disk image
    print("\n=== Phase 2: Verifier ===")
    verifier_cmd = [
        "dd",
        f"if={disk_image}",
        "bs=512",
        "count=1",
    ]
    verifier_result = _run_phase("verifier", verifier_cmd, run_dir)
    print(f"Verifier exit: {verifier_result['exit_status']}")

    # Verify the content matches
    if verifier_result["success"]:
        with open(disk_image, "rb") as f:
            read_data = f.read(len(TEST_FILE_CONTENT))
        if read_data == TEST_FILE_CONTENT.encode():
            print("Content verification: PASS")
            content_match = True
        else:
            print("Content verification: FAIL")
            content_match = False
        verifier_result["content_match"] = content_match
    else:
        verifier_result["content_match"] = False

    # Build manifest
    manifest = {
        "schema_version": 1,
        "run_id": run_id,
        "source": {
            "commit": source_commit,
            "dirty_tree": dirty_tree,
        },
        "disk_image": {
            "path": str(disk_image),
            "size_bytes": disk_image.stat().st_size if disk_image.exists() else 0,
            "sha256": _file_sha256(disk_image),
        },
        "phases": {
            "writer": writer_result,
            "verifier": verifier_result,
        },
        "overall_success": writer_result["success"] and verifier_result["success"] and verifier_result.get("content_match", False),
        "note": "Host file round trip, NOT AIOS persistence. Does not boot AIOS, mount the image through AIOS, or execute the guest writer/verifier sequence.",
    }

    manifest_path = run_dir / "manifest.json"
    manifest_path.write_text(json.dumps(manifest, indent=2) + "\n")

    print(f"\nOverall success: {manifest['overall_success']}")
    print(f"Manifest: {manifest_path}")

    if not keep_artifacts:
        print(f"Artifacts in: {run_dir}")

    if manifest["overall_success"]:
        return 0
    return 1


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Writer/Verifier persistence sequence for AIOS storage"
    )
    parser.add_argument(
        "--output-dir",
        default=str(DEFAULT_OUTPUT_DIR),
        help=f"Output directory (default: {DEFAULT_OUTPUT_DIR})",
    )
    parser.add_argument(
        "--disk-image-size-mb",
        type=int,
        default=DISK_IMAGE_SIZE_MB,
        help=f"Disk image size in MB (default: {DISK_IMAGE_SIZE_MB})",
    )
    parser.add_argument(
        "--keep-artifacts",
        action="store_true",
        help="Keep artifacts even on failure",
    )
    args = parser.parse_args()

    output_dir = Path(args.output_dir)

    return run_writer_verifier(
        output_dir=output_dir,
        disk_image_size_mb=args.disk_image_size_mb,
        keep_artifacts=args.keep_artifacts,
    )


if __name__ == "__main__":
    sys.exit(main())
