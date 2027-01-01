"""Compare the SDK to both Rust ABI declarations and exercise ELF rejection."""
import re
import runpy
import struct
import sys
from pathlib import Path

sdk = Path(__file__).resolve().parents[1]
root = sdk.parents[1]
check = runpy.run_path(str(sdk / "verify.py"))["check"]


def require(ok, detail):
    if not ok:
        raise SystemExit(detail)


ops = dict(re.findall(r"\b(SYS_\w+)\s*=\s*(\d+)", (sdk / "src/os.c").read_text()))
require(len(ops) == 13, "incomplete SDK syscall table")
for path in ("kernel/src/syscall.rs", "user/userlib/src/lib.rs"):
    rust = dict(re.findall(r"pub const (SYS_\w+): u64 = (\d+);", (root / path).read_text()))
    for key, value in ops.items():
        require(rust.get(key) == value, f"{path} disagrees with {key}={value}")
require("const CONSOLE_MAX: usize = 256;" in (root / "kernel/src/syscall.rs").read_text(),
        "review console limit")
print(f"MEOW_ABI_OK calls={len(ops)}")


def refused(bad):
    try:
        check(bad)
    except (ValueError, struct.error):
        return
    raise SystemExit("bad image accepted")


for path in sys.argv[1:]:
    data = Path(path).read_bytes()
    require(check(data) == 3, "demo needs separate code, constants and data")
    ph = struct.unpack_from("<Q", data, 32)[0]
    refused(data[:60])
    for offset, fmt, value in [
        (16, "H", 3), (18, "H", 183), (24, "Q", 0x401000), (60, "H", 0),
        (ph, "I", 3), (ph + 4, "I", 7), (ph + 8, "Q", 4097),
        (ph + 40, "Q", 0x400001), (ph + 56 + 16, "Q", 0x400000),
    ]:
        changed = bytearray(data)
        struct.pack_into("<" + fmt, changed, offset, value)
        refused(changed)
    print(f"MEOW_NEGATIVE_ELF_OK image={Path(path).name} rejected=10")
