"""Read back one disposable MEOW OS host build. No guest entry point."""
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess as sp
import sys

ROOT = Path.cwd()
TEMP = Path(os.environ["RUNNER_TEMP"])
CATALOG = "cb8490ebebe2396fb8684a966031605d53684d31c1a8669a0e532986d76becce"
CHECKED = "520fdfbfec5dd8edcef06572939f829ebbcf6fc5776aa6466132ac77111d0b54"
SELF = "tests/robot-stability/desktop_receipt.py"
NV = "84225abe7d4097cf51fb43c7fbe33441f9d38603"


def need(cond, issue):
    if not cond:
        raise RuntimeError(issue)


def hashof(contents):
    return hashlib.sha256(contents).hexdigest()


def read(p):
    need(p.resolve() == p and stat.S_ISREG(p.lstat().st_mode), "non-regular source")
    return p.read_bytes()


def git(*args):
    return sp.check_output(["git", "--no-optional-locks", *args])


def verify_source():
    need(os.environ.get("RUNNER_ENVIRONMENT") == "github-hosted" and os.geteuid() != 0, "host")
    need(os.environ.get("CARGO_BUILD_JOBS") == "1" and os.environ["RUNNER_OS"] == "Linux", "build mode")
    need(git("rev-parse","HEAD").decode().strip() == os.environ["SOURCE_SHA"], "revision")
    need(git("-C","nv-upstream","rev-parse","HEAD").decode().strip() == NV, "NVIDIA pin")
    need(not git("diff","--name-only","HEAD","--"), "tracked changes")
    names = sorted(git("ls-files","-z").decode().split("\0")[:-1])
    need(SELF in names and len(names) == len(set(names)) == 1128, "source count")
    manifest = "".join(hashof(read(ROOT / f))+"  "+f+"\n" for f in names if f != SELF)
    need(hashof(manifest.encode()) == CHECKED, "source bytes")
    need(hashof(read(ROOT / SELF)) == os.environ["RECEIPT_PIN"], "checker pin")
    need(hashof(read(ROOT/"tests/robot-stability/inputs.sha256")) == CATALOG, "catalog")
    return manifest


def receipt():
    manifest = verify_source()
    roots = list(TEMP.glob("virtual-*/aios-host.*"))
    need(len(roots) == 1, "stale build")
    work, = roots
    need(work.resolve() == work and stat.S_IMODE(work.stat().st_mode) == 0o700
         and work.stat().st_uid == os.geteuid(), "builder directory")
    need(read(work.parent/"location") == (str(work)+"\n").encode(), "workspace marker")
    out = work/"output"
    source = work/"revision-f/source"
    cargo = out/"cargo"
    binaries = source/"kernel/embedded"
    disk = read(out/"base.img")
    efi = read(cargo/"x86_64-unknown-uefi/release/aios-kernel.efi")
    actual = read(out/"from-fat.efi")
    need(len(disk) == 48*1024*1024 and efi.startswith(b"MZ"), "media dimensions")
    need(disk == read(out/"recreated.img"), "different second disk")
    need(efi == actual == sp.check_output(["mtype","-i",str(out/"base.img"),"::/EFI/BOOT/BOOTX64.EFI"]),
         "firmware readback")
    need(hashof(read(work/"inputs.sha256")) == CATALOG, "effective source catalog")
    entries = {}
    for row in read(out/"inventory.log").decode().splitlines():
        match = re.fullmatch(r"EMBED_PRESENT ([a-z0-9_]+) ([1-9]\d*)", row)
        if match:
            name, size = match.groups()
            need(name not in entries, "duplicate program")
            body = read(binaries/name)
            origin = (ROOT/"kernel/embedded"/name if name == "imgfilter_sse2"
                      else cargo/"x86_64-unknown-none/release"/name)
            need(body.startswith(b"\x7fELF") and len(body) == int(size)
                 and body == read(origin) and body in efi, "mismatched embedding " + name)
            entries[name] = {"size": len(body), "sha256": hashof(body)}
    need("imgfilter_sse2" in entries and len(entries) == 34
         and set(entries) == {p.name for p in binaries.iterdir()}, "invalid embedding set")
    ledger = dict(schema=1, commit=os.environ["SOURCE_SHA"], nv=NV, branch=os.environ["GITHUB_REF_NAME"],
                  run=int(os.environ["GITHUB_RUN_ID"]), attempt=int(os.environ["GITHUB_RUN_ATTEMPT"]),
                  source_sha256=CHECKED, checker_sha256=os.environ["RECEIPT_PIN"], catalog=CATALOG,
                  embedded=entries, rebuilt=33, preserved="imgfilter_sse2", jobs=1, classification="host-only",
                  disk={"bytes":len(disk), "sha256":hashof(disk)}, efi={"bytes":len(efi), "sha256":hashof(efi)})
    data = json.dumps(ledger, sort_keys=True, indent=2).encode()+b"\n"
    dest = TEMP/"aios-verified-media"
    dest.mkdir(mode=0o700)

    def write(name, body):
        with (dest/name).open("xb") as f:
            f.write(body)
            f.flush()
            os.fsync(f.fileno())
        need(read(dest/name) == body and stat.S_IMODE((dest/name).stat().st_mode) == 0o600, "copy check")

    write("desktop.json", data)
    write("from-fat.efi", efi)
    write("base.img", disk)
    write("sources.sha256", manifest.encode())
    filed = sorted(dest.iterdir())
    ledger_text = "".join(hashof(read(f))+"  "+f.name+"\n" for f in filed).encode()
    write("SHA256SUMS", ledger_text)
    sp.run(["sha256sum","--check","--strict","SHA256SUMS"], cwd=dest, check=True)
    check = json.loads(read(dest/"desktop.json"))
    need(check == ledger and manifest == verify_source(), "sidecar or source changed")
    print("DESKTOP_RECEIPT_V1", hashof(ledger_text), hashof(data), hashof(disk), hashof(efi),
          len(entries), CHECKED, CATALOG, "host-only")


if __name__ == "__main__":
    os.umask(0o077)
    need(sys.flags.isolated and sys.dont_write_bytecode and len(sys.argv)==2, "invocation")
    if sys.argv[1] == "before":
        verify_source()
        need(not list(TEMP.glob("virtual-*/aios-host.*")) and not os.path.lexists(TEMP/"aios-verified-media"),
             "occupied runner")
        print("DESKTOP_INPUTS", CHECKED, CATALOG)
    elif sys.argv[1] == "receipt":
        receipt()
    else:
        raise SystemExit("unknown stage")
