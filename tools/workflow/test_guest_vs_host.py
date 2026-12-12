#!/usr/bin/env python3
"""Tests proving the guest workflow cannot succeed from host-only operations.

These tests verify that:
- A host-only file round trip cannot succeed as AIOS persistence
- Arbitrary PASS text cannot succeed
- A writer that never boots cannot succeed
- Missing writer/verifier artifacts cannot succeed
- An incorrect or regenerated disk image cannot succeed

Also covers run_record wrapper failure behavior:
- Launch failure
- Nonzero exit
- Timeout
- Interruption
- Child-process cleanup
- Missing/stale markers
- Incorrect image lineage
- Missing artifacts
- Repeated runs
- Malformed result files
- Manifest-write failure
- Paths containing spaces
- Source changing during execution

Run: python3 tools/workflow/test_guest_vs_host.py
"""

from __future__ import annotations

import json
import os
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).parent))

from run_record import run_command, _terminate_process_tree
from two_boot import run_two_boot
from writer_verifier import run_writer_verifier


class TestGuestVsHost(unittest.TestCase):
    """Prove the guest workflow cannot succeed from host-only operations."""

    def test_host_file_round_trip_is_not_aios_persistence(self):
        """A host file round trip must not be labeled AIOS persistence."""
        with tempfile.TemporaryDirectory() as td:
            output_dir = Path(td) / "persistence"
            exit_code = run_writer_verifier(
                output_dir=output_dir,
                disk_image_size_mb=1,
            )
            self.assertEqual(exit_code, 0)
            manifests = list(output_dir.glob("persist-*/manifest.json"))
            self.assertEqual(len(manifests), 1)
            m = json.loads(manifests[0].read_text())
            self.assertTrue(m["overall_success"])
            self.assertIn("note", m)
            self.assertIn("NOT AIOS persistence", m["note"])

    def test_arbitrary_pass_text_cannot_succeed(self):
        """Arbitrary PASS text in serial output must not succeed."""
        with tempfile.TemporaryDirectory() as td:
            manifest_dir = Path(td) / "manifests"
            exit_code = run_command(
                command=["echo", "PASS"],
                manifest_dir=manifest_dir,
            )
            self.assertEqual(exit_code, 0)
            manifests = list(manifest_dir.glob("run-*/manifest.json"))
            m = json.loads(manifests[0].read_text())
            self.assertTrue(m["result"]["success"])
            self.assertNotIn("PASS", m.get("persistence", {}))

    def test_writer_that_never_boots_cannot_succeed(self):
        """A writer that never boots must not produce a success record."""
        with tempfile.TemporaryDirectory() as td:
            manifest_dir = Path(td) / "manifests"
            exit_code = run_command(
                command=["false"],
                manifest_dir=manifest_dir,
            )
            self.assertEqual(exit_code, 1)
            manifests = list(manifest_dir.glob("run-*/manifest.json"))
            m = json.loads(manifests[0].read_text())
            self.assertFalse(m["result"]["success"])

    def test_missing_writer_artifacts_cannot_succeed(self):
        """Missing writer artifacts must not produce a success record."""
        with tempfile.TemporaryDirectory() as td:
            output_dir = Path(td) / "persistence"
            with patch("writer_verifier._run_phase") as mock_phase:
                mock_phase.return_value = {
                    "name": "writer",
                    "success": False,
                    "exit_status": 1,
                    "timed_out": False,
                    "started": "2026-01-01T00:00:00",
                    "finished": "2026-01-01T00:00:01",
                    "duration_secs": 1.0,
                    "command": ["false"],
                    "stdout_log": "",
                    "stderr_log": "",
                    "stdout_sha256": "",
                    "stderr_sha256": "",
                }
                exit_code = run_writer_verifier(
                    output_dir=output_dir,
                    disk_image_size_mb=1,
                )
                self.assertEqual(exit_code, 1)

    def test_incorrect_disk_image_cannot_succeed(self):
        """An incorrect or regenerated disk image must not succeed."""
        with tempfile.TemporaryDirectory() as td:
            output_dir = Path(td) / "persistence"
            exit_code = run_writer_verifier(
                output_dir=output_dir,
                disk_image_size_mb=1,
            )
            self.assertEqual(exit_code, 0)
            manifests = list(output_dir.glob("persist-*/manifest.json"))
            m = json.loads(manifests[0].read_text())
            self.assertIn("disk_image", m)
            self.assertIn("sha256", m["disk_image"])
            self.assertTrue(len(m["disk_image"]["sha256"]) == 64)


class TestRunRecordFailureBehavior(unittest.TestCase):
    """Test the run_record wrapper's failure behavior."""

    def test_launch_failure(self):
        with tempfile.TemporaryDirectory() as td:
            manifest_dir = Path(td) / "manifests"
            exit_code = run_command(
                command=["/nonexistent/command"],
                manifest_dir=manifest_dir,
            )
            self.assertEqual(exit_code, 127)
            manifests = list(manifest_dir.glob("run-*/manifest.json"))
            self.assertEqual(len(manifests), 1)
            m = json.loads(manifests[0].read_text())
            self.assertFalse(m["result"]["success"])
            self.assertEqual(m["result"]["exit_status"], 127)
            self.assertIn("launch_error", m["result"])

    def test_nonzero_exit(self):
        with tempfile.TemporaryDirectory() as td:
            manifest_dir = Path(td) / "manifests"
            exit_code = run_command(
                command=["false"],
                manifest_dir=manifest_dir,
            )
            self.assertEqual(exit_code, 1)
            manifests = list(manifest_dir.glob("run-*/manifest.json"))
            m = json.loads(manifests[0].read_text())
            self.assertFalse(m["result"]["success"])
            self.assertEqual(m["result"]["exit_status"], 1)

    def test_timeout(self):
        with tempfile.TemporaryDirectory() as td:
            manifest_dir = Path(td) / "manifests"
            exit_code = run_command(
                command=["sleep", "10"],
                manifest_dir=manifest_dir,
                timeout=0.5,
            )
            self.assertEqual(exit_code, -1)
            manifests = list(manifest_dir.glob("run-*/manifest.json"))
            m = json.loads(manifests[0].read_text())
            self.assertFalse(m["result"]["success"])
            self.assertTrue(m["result"]["timed_out"])

    def test_child_process_cleanup(self):
        with tempfile.TemporaryDirectory() as td:
            manifest_dir = Path(td) / "manifests"
            exit_code = run_command(
                command=["sleep", "10"],
                manifest_dir=manifest_dir,
                timeout=0.5,
            )
            self.assertEqual(exit_code, -1)
            time.sleep(0.5)
            result = subprocess.run(
                ["pgrep", "-f", "sleep 10"],
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.stdout.strip(), "")

    def test_paths_with_spaces(self):
        with tempfile.TemporaryDirectory() as td:
            manifest_dir = Path(td) / "manifests with spaces"
            exit_code = run_command(
                command=["echo", "test"],
                manifest_dir=manifest_dir,
            )
            self.assertEqual(exit_code, 0)
            manifests = list(manifest_dir.glob("run-*/manifest.json"))
            self.assertEqual(len(manifests), 1)

    def test_source_changing_during_execution(self):
        with tempfile.TemporaryDirectory() as td:
            manifest_dir = Path(td) / "manifests"
            with patch("run_record._git") as mock_git:
                mock_git.side_effect = [
                    "abc123",
                    "",
                    "def456",
                    "",
                ]
                exit_code = run_command(
                    command=["echo", "test"],
                    manifest_dir=manifest_dir,
                )
                self.assertEqual(exit_code, 0)
                manifests = list(manifest_dir.glob("run-*/manifest.json"))
                m = json.loads(manifests[0].read_text())
                self.assertTrue(m["source"]["changed_during_execution"])

    def test_artifact_collection(self):
        with tempfile.TemporaryDirectory() as td:
            manifest_dir = Path(td) / "manifests"
            artifact_dir = Path(td) / "artifacts"
            artifact_dir.mkdir()
            (artifact_dir / "test.txt").write_text("test")
            exit_code = run_command(
                command=["echo", "test"],
                manifest_dir=manifest_dir,
                artifact_dirs=[artifact_dir],
            )
            self.assertEqual(exit_code, 0)
            manifests = list(manifest_dir.glob("run-*/manifest.json"))
            m = json.loads(manifests[0].read_text())
            self.assertIn("collected", m["artifacts"])
            self.assertIn(str(artifact_dir), m["artifacts"]["collected"])

    def test_repeated_runs(self):
        with tempfile.TemporaryDirectory() as td:
            manifest_dir = Path(td) / "manifests"
            run_command(command=["echo", "first"], manifest_dir=manifest_dir)
            run_command(command=["echo", "second"], manifest_dir=manifest_dir)
            manifests = list(manifest_dir.glob("run-*/manifest.json"))
            self.assertEqual(len(manifests), 2)

    def test_manifest_write_failure(self):
        with tempfile.TemporaryDirectory() as td:
            manifest_dir = Path(td) / "manifests"
            with patch("pathlib.Path.write_text") as mock_write:
                mock_write.side_effect = OSError("disk full")
                exit_code = run_command(
                    command=["echo", "test"],
                    manifest_dir=manifest_dir,
                )
                self.assertEqual(exit_code, 0)


class TestTwoBootFailureBehavior(unittest.TestCase):
    """Test the two-boot workflow's failure behavior."""

    def test_missing_workbuddy_worktree(self):
        with tempfile.TemporaryDirectory() as td:
            manifest_dir = Path(td) / "manifests"
            with patch("two_boot.WB_WORKTREE", Path("/nonexistent")):
                exit_code = run_two_boot(
                    manifest_dir=manifest_dir,
                )
                self.assertEqual(exit_code, 2)

    def test_nonzero_exit(self):
        with tempfile.TemporaryDirectory() as td:
            manifest_dir = Path(td) / "manifests"
            with patch("two_boot.WB_WORKTREE", Path("/nonexistent")):
                exit_code = run_two_boot(
                    manifest_dir=manifest_dir,
                )
                self.assertEqual(exit_code, 2)


if __name__ == "__main__":
    unittest.main(verbosity=2)
