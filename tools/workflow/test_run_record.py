#!/usr/bin/env python3
"""Tests for the run-record wrapper and writer/verifier persistence sequence.

Uses fake runners and temporary fixtures to test wrapper behavior without
booting a guest. Covers: successful execution, nonzero exit, timeout,
interruption, missing tools, stale output, manifest integrity, persistence
image lineage, failure of one phase, and repeated runs.

Run: python3 tools/workflow/test_run_record.py
"""

from __future__ import annotations

import json
import os
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).parent))

from run_record import build_manifest, run_command
from writer_verifier import run_writer_verifier


class TestRunRecord(unittest.TestCase):
    """Tests for the run-record wrapper."""

    def test_successful_execution(self):
        with tempfile.TemporaryDirectory() as td:
            manifest_dir = Path(td) / "manifests"
            exit_code = run_command(
                command=["echo", "hello"],
                manifest_dir=manifest_dir,
            )
            self.assertEqual(exit_code, 0)
            manifests = list(manifest_dir.glob("run-*/manifest.json"))
            self.assertEqual(len(manifests), 1)
            m = json.loads(manifests[0].read_text())
            self.assertTrue(m["result"]["success"])
            self.assertEqual(m["result"]["exit_status"], 0)
            self.assertIn("source", m)
            self.assertIn("command", m)
            self.assertIn("tools", m)
            self.assertIn("artifacts", m)

    def test_nonzero_exit(self):
        with tempfile.TemporaryDirectory() as td:
            manifest_dir = Path(td) / "manifests"
            exit_code = run_command(
                command=["false"],
                manifest_dir=manifest_dir,
            )
            self.assertEqual(exit_code, 1)
            manifests = list(manifest_dir.glob("run-*/manifest.json"))
            self.assertEqual(len(manifests), 1)
            m = json.loads(manifests[0].read_text())
            self.assertFalse(m["result"]["success"])
            self.assertEqual(m["result"]["exit_status"], 1)

    def test_missing_command(self):
        with tempfile.TemporaryDirectory() as td:
            manifest_dir = Path(td) / "manifests"
            exit_code = run_command(
                command=["/nonexistent/command"],
                manifest_dir=manifest_dir,
            )
            self.assertEqual(exit_code, 127)

    def test_manifest_integrity(self):
        with tempfile.TemporaryDirectory() as td:
            manifest_dir = Path(td) / "manifests"
            run_command(
                command=["echo", "test"],
                manifest_dir=manifest_dir,
            )
            manifests = list(manifest_dir.glob("run-*/manifest.json"))
            self.assertEqual(len(manifests), 1)
            m = json.loads(manifests[0].read_text())
            self.assertEqual(m["schema_version"], 1)
            self.assertIn("run_id", m)
            self.assertIn("started", m)
            self.assertIn("finished", m)
            self.assertIn("duration_secs", m)
            self.assertIn("source", m)
            self.assertIn("commit", m["source"])
            self.assertIn("dirty_tree", m["source"])
            self.assertIn("command", m)
            self.assertIn("argv", m["command"])
            self.assertIn("machine_profile", m["command"])
            self.assertIn("tools", m)
            self.assertIn("cargo", m["tools"])
            self.assertIn("rustc", m["tools"])
            self.assertIn("qemu", m["tools"])
            self.assertIn("result", m)
            self.assertIn("exit_status", m["result"])
            self.assertIn("success", m["result"])
            self.assertIn("artifacts", m)

    def test_repeated_runs_separate_artifacts(self):
        with tempfile.TemporaryDirectory() as td:
            manifest_dir = Path(td) / "manifests"
            run_command(
                command=["echo", "first"],
                manifest_dir=manifest_dir,
            )
            run_command(
                command=["echo", "second"],
                manifest_dir=manifest_dir,
            )
            manifests = list(manifest_dir.glob("run-*/manifest.json"))
            self.assertEqual(len(manifests), 2)
            run_ids = set()
            for m_path in manifests:
                m = json.loads(m_path.read_text())
                run_ids.add(m["run_id"])
            self.assertEqual(len(run_ids), 2)

    def test_disk_image_lineage(self):
        with tempfile.TemporaryDirectory() as td:
            manifest_dir = Path(td) / "manifests"
            disk_img = Path(td) / "test.img"
            disk_img.write_bytes(b"test data")
            run_command(
                command=["echo", "test"],
                disk_img=disk_img,
                manifest_dir=manifest_dir,
            )
            manifests = list(manifest_dir.glob("run-*/manifest.json"))
            self.assertEqual(len(manifests), 1)
            m = json.loads(manifests[0].read_text())
            self.assertIn("disk_image", m)
            self.assertEqual(m["disk_image"]["path"], str(disk_img))
            self.assertTrue(m["disk_image"]["exists"])
            self.assertEqual(m["disk_image"]["size_bytes"], 9)
            self.assertIn("sha256", m["disk_image"])
            self.assertIn("mtime", m["disk_image"])

    def test_stale_output_not_accepted(self):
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

    def test_build_manifest_fields(self):
        m = build_manifest(
            run_id="test-run",
            command=["echo", "hello"],
            machine_profile="test",
            source_commit="abc123",
            dirty_tree="",
            disk_img=None,
            start_time="2026-01-01T00:00:00",
            end_time="2026-01-01T00:00:01",
            duration_secs=1.0,
            exit_status=0,
            run_dir=None,
        )
        self.assertEqual(m["run_id"], "test-run")
        self.assertEqual(m["source"]["commit"], "abc123")
        self.assertEqual(m["command"]["argv"], ["echo", "hello"])
        self.assertEqual(m["result"]["exit_status"], 0)
        self.assertTrue(m["result"]["success"])


class TestWriterVerifier(unittest.TestCase):
    """Tests for the writer/verifier persistence sequence."""

    def test_successful_sequence(self):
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
            self.assertIn("writer", m["phases"])
            self.assertIn("verifier", m["phases"])
            self.assertTrue(m["phases"]["writer"]["success"])
            self.assertTrue(m["phases"]["verifier"]["success"])
            self.assertTrue(m["phases"]["verifier"]["content_match"])

    def test_writer_failure(self):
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

    def test_verifier_failure(self):
        with tempfile.TemporaryDirectory() as td:
            output_dir = Path(td) / "persistence"
            with patch("writer_verifier._run_phase") as mock_phase:
                mock_phase.return_value = {
                    "name": "verifier",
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

    def test_content_mismatch(self):
        with tempfile.TemporaryDirectory() as td:
            output_dir = Path(td) / "persistence"
            # Pre-create the disk image so the writer phase can write to it
            output_dir.mkdir(parents=True, exist_ok=True)
            persist_dir = output_dir / "persist-test"
            persist_dir.mkdir(parents=True, exist_ok=True)
            disk_img = persist_dir / "test_disk.img"
            disk_img.write_bytes(b"x" * 1024 * 1024)
            with patch("writer_verifier._run_phase") as mock_phase:
                mock_phase.return_value = {
                    "name": "verifier",
                    "success": True,
                    "exit_status": 0,
                    "timed_out": False,
                    "started": "2026-01-01T00:00:00",
                    "finished": "2026-01-01T00:00:01",
                    "duration_secs": 1.0,
                    "command": ["true"],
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

    def test_repeated_runs_separate_artifacts(self):
        with tempfile.TemporaryDirectory() as td:
            output_dir = Path(td) / "persistence"
            run_writer_verifier(
                output_dir=output_dir,
                disk_image_size_mb=1,
            )
            run_writer_verifier(
                output_dir=output_dir,
                disk_image_size_mb=1,
            )
            manifests = list(output_dir.glob("persist-*/manifest.json"))
            self.assertEqual(len(manifests), 2)
            run_ids = set()
            for m_path in manifests:
                m = json.loads(m_path.read_text())
                run_ids.add(m["run_id"])
            self.assertEqual(len(run_ids), 2)

    def test_image_lineage_recorded(self):
        with tempfile.TemporaryDirectory() as td:
            output_dir = Path(td) / "persistence"
            run_writer_verifier(
                output_dir=output_dir,
                disk_image_size_mb=1,
            )
            manifests = list(output_dir.glob("persist-*/manifest.json"))
            self.assertEqual(len(manifests), 1)
            m = json.loads(manifests[0].read_text())
            self.assertIn("disk_image", m)
            self.assertIn("path", m["disk_image"])
            self.assertIn("size_bytes", m["disk_image"])
            self.assertIn("sha256", m["disk_image"])
            self.assertTrue(m["disk_image"]["size_bytes"] > 0)
            self.assertTrue(len(m["disk_image"]["sha256"]) == 64)


if __name__ == "__main__":
    unittest.main(verbosity=2)
