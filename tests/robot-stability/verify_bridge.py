"""Verify complete, fresh synthetic bridge runs. No real model or guest."""
import hashlib
import json
from pathlib import Path
import sys

assert __debug__ and len(sys.argv) == 2
report = json.loads(Path(sys.argv[1]).read_bytes())
assert report["hardware"] is report["guest"] is False
assert report["model"] == "scripted endpoint only"
assert len(set(report["passed"])) == len(report["passed"]) == 12
assert set(report["code"]) == {"records/vision_reply.py", "records/eye.py"}
for source, expected in report["code"].items():
    assert hashlib.sha256(Path(source).read_bytes()).hexdigest() == expected
for key, value in {
    "worker_recoveries": 6,
    "refused_malformed_streams": 6,
    "refused_stream_cuts": 595,
    "refused_stream_fields": 16,
    "rejected_crc_changes": 384,
    "round_trips": 384,
    "barriers": 98,
    "consecutive_final_turns": 64,
    "ended_doubles": 30,
}.items():
    assert report["counts"][key] == value, (key, report["counts"][key], value)
print("Verified 12 independent groups, 64 consecutive turns, 6 worker recoveries.")
