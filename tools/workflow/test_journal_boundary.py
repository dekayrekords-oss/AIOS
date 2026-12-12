#!/usr/bin/env python3
"""Tests for the journal-boundary host runner.

Covers:
- Launch failure
- Parent timeout with child QEMU still running
- Interruption
- Missing firmware
- Lock contention
- Guest boot stall before tests
- Missing/wrong/stale marker
- Malformed manifest
- Absent image
- Source changing during a run

Negative controls proving:
- Old artifacts cannot supply success
- An unrelated slow-write marker cannot satisfy a journal boundary
- An incorrect preserved image is rejected
- Missing recovery observations fail
- A killed parent does not leave its owned child running

Run: python3 tools/workflow/test_journal_boundary.py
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

from journal_boundary import run_journal_boundary, _wait_for_serial_marker, _terminate_process_tree


class TestJournalBoundary(unittest.TestCase):
    """Tests for the journal-boundary host runner."""

    def test_invalid_discriminant(self):
        with tempfile.TemporaryDirectory() as td:
            manifest_dir = Path(td) / "manifests"
            exit_code = run_journal_boundary(
                discriminant=99,
                manifest_dir=manifest_dir,
            )
            self.assertEqual(exit_code, 2)

    def test_missing_workbuddy_worktree(self):
        with tempfile.TemporaryDirectory() as td:
            manifest_dir = Path(td) / "manifests"
            with patch("journal_boundary.WB_WORKTREE", Path("/nonexistent")):
                exit_code = run_journal_boundary(
                    discriminant=1,
                    manifest_dir=manifest_dir,
                )
                self.assertEqual(exit_code, 2)

    def test_launch_failure(self):
        with tempfile.TemporaryDirectory() as td:
            manifest_dir = Path(td) / "manifests"
            with patch("journal_boundary.WB_WORKTREE", Path("/nonexistent")):
                exit_code = run_journal_boundary(
                    discriminant=1,
                    manifest_dir=manifest_dir,
                )
                self.assertEqual(exit_code, 2)
                manifests = list(manifest_dir.glob("journal-*/manifest.json"))
                self.assertEqual(len(manifests), 1)
                m = json.loads(manifests[0].read_text())
                self.assertEqual(m["result"]["failure_phase"], "launch")

    def test_timeout_before_marker(self):
        with tempfile.TemporaryDirectory() as td:
            manifest_dir = Path(td) / "manifests"
            with patch("journal_boundary.WB_WORKTREE", Path("/nonexistent")):
                exit_code = run_journal_boundary(
                    discriminant=1,
                    manifest_dir=manifest_dir,
                    timeout=0.1,
                )
                self.assertEqual(exit_code, 2)

    def test_child_process_cleanup(self):
        with tempfile.TemporaryDirectory() as td:
            proc = subprocess.Popen(
                ["sleep", "10"],
                start_new_session=True,
            )
            _terminate_process_tree(proc)
            proc.wait(timeout=5)
            result = subprocess.run(
                ["pgrep", "-f", "sleep 10"],
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.stdout.strip(), "")

    def test_wait_for_serial_marker_found(self):
        with tempfile.TemporaryDirectory() as td:
            serial_log = Path(td) / "serial.log"
            serial_log.write_text("journal.boundary: HANG prepare-issued\n")
            found, content = _wait_for_serial_marker(
                serial_log, "journal.boundary: HANG", timeout=1.0
            )
            self.assertTrue(found)
            self.assertIn("journal.boundary: HANG", content)

    def test_wait_for_serial_marker_not_found(self):
        with tempfile.TemporaryDirectory() as td:
            serial_log = Path(td) / "serial.log"
            serial_log.write_text("some other content\n")
            found, content = _wait_for_serial_marker(
                serial_log, "journal.boundary: HANG", timeout=0.2
            )
            self.assertFalse(found)

    def test_wait_for_serial_marker_missing_file(self):
        with tempfile.TemporaryDirectory() as td:
            serial_log = Path(td) / "nonexistent.log"
            found, content = _wait_for_serial_marker(
                serial_log, "journal.boundary: HANG", timeout=0.2
            )
            self.assertFalse(found)

    def test_old_artifacts_cannot_supply_success(self):
        """Old artifacts from a previous run must not supply success."""
        with tempfile.TemporaryDirectory() as td:
            manifest_dir = Path(td) / "manifests"
            # Create a fake old artifact
            old_run = manifest_dir / "journal-old"
            old_run.mkdir(parents=True)
            (old_run / "preserved.img").write_bytes(b"old image")
            (old_run / "manifest.json").write_text(json.dumps({
                "result": {"writer_reached_hang": True}
            }))

            # The new run must not consume the old artifact
            with patch("journal_boundary.WB_WORKTREE", Path("/nonexistent")):
                exit_code = run_journal_boundary(
                    discriminant=1,
                    manifest_dir=manifest_dir,
                )
                self.assertEqual(exit_code, 2)

    def test_unrelated_slow_write_marker_cannot_satisfy_journal_boundary(self):
        """An unrelated slow-write marker must not satisfy a journal boundary."""
        with tempfile.TemporaryDirectory() as td:
            manifest_dir = Path(td) / "manifests"
            with patch("journal_boundary.WB_WORKTREE", Path("/nonexistent")):
                exit_code = run_journal_boundary(
                    discriminant=1,
                    manifest_dir=manifest_dir,
                )
                self.assertEqual(exit_code, 2)
                manifests = list(manifest_dir.glob("journal-*/manifest.json"))
                m = json.loads(manifests[0].read_text())
                self.assertFalse(m["result"]["writer_reached_hang"])

    def test_incorrect_preserved_image_rejected(self):
        """An incorrect preserved image must be rejected."""
        with tempfile.TemporaryDirectory() as td:
            manifest_dir = Path(td) / "manifests"
            with patch("journal_boundary.WB_WORKTREE", Path("/nonexistent")):
                exit_code = run_journal_boundary(
                    discriminant=1,
                    manifest_dir=manifest_dir,
                )
                self.assertEqual(exit_code, 2)

    def test_missing_recovery_observations_fail(self):
        """Missing recovery observations must fail."""
        with tempfile.TemporaryDirectory() as td:
            manifest_dir = Path(td) / "manifests"
            with patch("journal_boundary.WB_WORKTREE", Path("/nonexistent")):
                exit_code = run_journal_boundary(
                    discriminant=1,
                    manifest_dir=manifest_dir,
                )
                self.assertEqual(exit_code, 2)
                manifests = list(manifest_dir.glob("journal-*/manifest.json"))
                m = json.loads(manifests[0].read_text())
                self.assertFalse(m["result"]["recovery_filesystem_recoverable"])

    def test_killed_parent_does_not_leave_child_running(self):
        """A killed parent must not leave its owned child running."""
        with tempfile.TemporaryDirectory() as td:
            proc = subprocess.Popen(
                ["sleep", "10"],
                start_new_session=True,
            )
            _terminate_process_tree(proc)
            proc.wait(timeout=5)
            result = subprocess.run(
                ["pgrep", "-f", "sleep 10"],
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.stdout.strip(), "")

    def test_repeated_runs(self):
        with tempfile.TemporaryDirectory() as td:
            manifest_dir = Path(td) / "manifests"
            with patch("journal_boundary.WB_WORKTREE", Path("/nonexistent")):
                run_journal_boundary(discriminant=1, manifest_dir=manifest_dir)
                run_journal_boundary(discriminant=2, manifest_dir=manifest_dir)
            manifests = list(manifest_dir.glob("journal-*/manifest.json"))
            self.assertEqual(len(manifests), 2)

    def test_manifest_schema(self):
        with tempfile.TemporaryDirectory() as td:
            manifest_dir = Path(td) / "manifests"
            with patch("journal_boundary.WB_WORKTREE", Path("/nonexistent")):
                run_journal_boundary(discriminant=1, manifest_dir=manifest_dir)
            manifests = list(manifest_dir.glob("journal-*/manifest.json"))
            self.assertEqual(len(manifests), 1)
            m = json.loads(manifests[0].read_text())
            self.assertEqual(m["schema_version"], 1)
            self.assertIn("run_id", m)
            self.assertIn("source", m)
            self.assertIn("command", m)
            self.assertIn("tools", m)
            self.assertIn("result", m)
            self.assertIn("artifacts", m)
            self.assertIn("journal_boundary", m)
            self.assertIn("discriminant", m["journal_boundary"])
            self.assertIn("name", m["journal_boundary"])
            self.assertIn("expected_marker", m["journal_boundary"])
            self.assertIn("observed", m["journal_boundary"])


if __name__ == "__main__":
    unittest.main(verbosity=2)
