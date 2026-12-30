"""Build a deterministic, unsigned sample envelope. No keys or executable install."""
import hashlib
import os
from pathlib import Path
import struct
import sys

def pack(lang):
    name, source, interface = {
        "rust": (b"swatch.rust", "example.rs", "client.rs"),
        "c": (b"swatch.c", "example.c", "app_v1.h"),
    }[lang]
    base = Path(__file__).resolve().parent
    body = (base / source).read_bytes()
    header = (base / interface).read_bytes()
    if not 1 <= len(body) <= 2048 or not 1 <= len(header) <= 8192:
        raise ValueError("sample limits exceeded")
    origin = hashlib.sha256(b"SWATCH01" + struct.pack("<I", len(header)) + header + body).digest()
    return (struct.pack("<8sBBHIQIH", b"MEOWPK01", 1, len(name), 1, 1, 1, 7, len(body))
            + origin + hashlib.sha256(body).digest() + name + body)

if __name__ == "__main__":
    if len(sys.argv) != 3 or sys.argv[1] not in ("c", "rust"):
        raise SystemExit("usage: bundle.py rust|c NEW-OUTPUT")
    blob = pack(sys.argv[1])
    os.umask(0o077)
    with open(sys.argv[2], "xb") as dst:
        dst.write(blob)
        dst.flush()
        os.fsync(dst.fileno())
    print("SOURCE_PACKAGE", sys.argv[1], len(blob), hashlib.sha256(blob).hexdigest())
