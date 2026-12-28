"""Single disposable Linux TCG test. Only the harness can launch a guest."""
import binascii
import contextlib
import hashlib
import os
from pathlib import Path
import re
import secrets
import shutil
import stat
import subprocess as sp
import sys
import tempfile
import time

LOCK = Path("/tmp/aios-qemu-lock")
ROOT = Path.cwd()
TEST = ROOT / "tests/robot-stability"
FIRMWARE = Path("/usr/share/OVMF")
EMULATOR = Path("/usr/bin/qemu-system-x86_64")
CATALOG = "22d176c821de221686f0766ca1f490684bc823c1daba1dd88339afbedf502153"
BUILDER = "6e81266953f52f31ec9852829d91fed7501dd7308a263d9d90829e69189db78f"
SELF = Path(__file__).absolute()


def need(ok, msg):
    if not ok:
        raise RuntimeError(msg)


def sha(p):
    with p.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def ident(path, mode=0o600, directory=False):
    s = path.lstat()
    allowed = stat.S_ISDIR(s.st_mode) if directory else stat.S_ISREG(s.st_mode) and s.st_nlink == 1
    need(allowed and s.st_uid == os.getuid() and stat.S_IMODE(s.st_mode) == mode
         and path.resolve() == path, "private identity")
    return s.st_dev, s.st_ino


def put(path, data):
    with path.open("xb") as f:
        f.write(data)
        f.flush()
        os.fsync(f.fileno())
    ident(path)
    need(sha(path) == hashlib.sha256(data).hexdigest(), "write readback")


def owns(path, directory_id, file_id, marker):
    try:
        return (ident(path, 0o700, True) == directory_id and
                ident(path / "owner") == file_id and
                (path / "owner").read_bytes() == marker and
                list(os.listdir(path)) == ["owner"])
    except (OSError, RuntimeError):
        return False


@contextlib.contextmanager
def lease(path):
    marker = secrets.token_bytes(32)
    path.mkdir(mode=0o700, exist_ok=False)
    directory_id = ident(path, 0o700, True)
    with contextlib.ExitStack() as stack:
        fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
        stack.callback(os.close, fd)
        need(os.path.samestat(os.fstat(fd), path.lstat()), "directory changed")
        put(path / "owner", marker)
        file_id = ident(path / "owner")
        entry = os.open("owner", os.O_RDONLY | os.O_NOFOLLOW, dir_fd=fd)
        stack.callback(os.close, entry)
        def verify():
            need(owns(path, directory_id, file_id, marker) and
                 os.path.samestat(os.fstat(fd), path.lstat()) and
                 os.path.samestat(os.fstat(entry), (path / "owner").lstat()) and
                 os.pread(entry, 33, 0) == marker, "lost lease identity")
        verify()
        try:
            yield verify
        finally:
            verify()
            os.unlink("owner", dir_fd=fd)
            need(os.path.samestat(os.fstat(fd), path.lstat()) and not os.listdir(fd), "lock changed")
            path.rmdir()
            need(not os.path.lexists(path), "lock still present")


def checks(temp):
    example = Path(temp, "test-owner")
    with lease(example) as verify:
        d = ident(example, 0o700, True)
        f = ident(example / "owner")
        token = (example / "owner").read_bytes()
        need(not owns(example, f, d, token), "identity refusal")
        need(not owns(example, d, f, b"wrong"), "token refusal")
        try:
            with lease(example):
                raise RuntimeError("duplicate acquired")
        except FileExistsError:
            pass
        verify()
    print("LOCK_CONTROLS active=refused wrong_token=refused wrong_inode=refused")


def conflict(comm, path):
    blocked = {"rustc", "rustfmt", "cargo", "cargo-clippy", "clippy-driver",
               "rustdoc", "rust-lld", "clang", "clang++", "ld.lld", "cc1", "gcc", "g++"}
    return (comm in blocked or Path(path).name in blocked or
            comm.startswith(("qemu-system", "qemu-kvm", "clang-")) or
            "/qemu-system-" in path or
            re.search(r"/(?:debug|release)/(?:deps|examples)/", path) is not None)


def census(stage, root, threshold):
    need(all(not os.environ.get(k) for k in (
        "RUSTC", "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER", "RUSTDOC", "RUSTFLAGS",
        "RUSTDOCFLAGS", "CARGO_ENCODED_RUSTFLAGS", "CARGO_BUILD_RUSTFLAGS",
        "CARGO_TARGET_X86_64_UNKNOWN_NONE_RUSTFLAGS", "CARGO_TARGET_X86_64_UNKNOWN_UEFI_RUSTFLAGS",
        "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS")), "toolchain overrides")
    stats = sp.check_output(["ps", "-eww", "-o", "pid=,ppid=,euid=,state=,comm:25=,exe="],
                            text=True, env={"PATH": "/usr/bin:/bin", "LC_ALL": "C"})
    table = {}
    for line in stats.splitlines():
        pid, ppid, uid, state, tail = line.strip().split(None, 4)
        match = re.fullmatch(r"(.+?)\s+(/.+|-|\?)", tail)
        need(match is not None, "incomplete process record")
        name, path = match.groups()
        table[int(pid)] = int(ppid), int(uid), state, name, path
    pid = os.getpid()
    job = set()
    while pid:
        need(pid in table and pid not in job, "job ancestry unavailable")
        job.add(pid)
        pid = table[pid][0]
    paths = others = protected = 0
    for pid, (parent, uid, state, name, path) in table.items():
        if state == "Z":
            need(pid not in job, "inactive job parent")
            continue
        need(not conflict(name, path), "conflicting compiler, test or emulator")
        if uid != os.geteuid():
            others += 1
            continue
        if path.startswith("/"):
            paths += 1
            continue
        par = table.get(parent, (0, -1, "", "absent", ""))
        service = ((name == "systemd" and parent == 1 and par[3] == "systemd") or
                   (name in {"(sd-pam)", "sd-pam"} and par[3] == "systemd"
                    and par[0] == 1 and par[1] == uid))
        if not service or pid in job:
            safe = lambda x: re.sub(r"[^A-Za-z0-9()._-]", "_", x)[:20]
            print("UNRESOLVED", safe(name), "parent", safe(par[3]), "job", pid in job)
            raise RuntimeError("unresolved workload")
        protected += 1
    need(table[os.getpid()][4] == os.path.realpath(sys.executable), "interpreter identity")
    load = os.getloadavg()[0]
    available = int(re.search(r"^MemAvailable:\s+(\d+) kB", Path("/proc/meminfo").read_text(), re.M)[1]) // 1024
    space = shutil.disk_usage(root).free // 2**20
    print("CENSUS", stage, "own", paths, "others", others, "protected-login", protected,
          "load", round(load, 2), "memory_mib", available, "disk_mib", space, flush=True)
    need(paths and load < 8 and available >= 4096 and space >= threshold, "capacity admission refused")


def verify_tree(work):
    need(work.name.startswith("aios-host.") and work.is_dir(), "invalid workspace")
    manifest = work / "inputs.sha256"
    need(sha(manifest) == CATALOG and len(manifest.read_text().splitlines()) == 752, "source count")
    sp.run(["sha256sum", "--check", "--quiet", "inputs.sha256"], cwd=work, check=True)
    sp.run(["git", "diff", "--exit-code", "--quiet", "HEAD", "--"], cwd=ROOT, check=True)


def scratch(i):
    data = bytearray(16 * 1024 * 1024)
    for lba in range(4):
        start = 512 * lba
        data[start:start+8] = b"AIOSBLK0"
        data[start+8:start+16] = lba.to_bytes(8, "little")
        data[start+16] = i
        data[start+24:start+512] = bytes((k*7+lba+i*131+13) & 255 for k in range(24, 512))
    return data


class Media:
    def __init__(self, stack, private, disk):
        self.root = private
        self.root_id = ident(private, 0o700, True)
        self.paths = {}
        self.fds = []
        self.options = []
        self.seeds = {}
        fixed = [FIRMWARE / "OVMF_CODE_4M.fd", FIRMWARE / "OVMF_VARS_4M.fd", disk]
        need(sum(p.stat().st_size for p in fixed[:2]) == 4194304, "firmware geometry")
        for i, name in enumerate(["code.fd", "vars.fd", "disk.img", "rw.img", "ro.img"], 1):
            target = private / name
            if i <= 3:
                origin = fixed[i-1]
                self.seeds[origin] = sha(origin)
                put(target, origin.read_bytes())
                need(sha(target) == self.seeds[origin], "copy identity")
            else:
                put(target, scratch(i-4))
            write = i in (2,3,4)
            self.paths[target] = (ident(target), sha(target), write, target.stat().st_size)
            for flags in ([os.O_RDONLY, os.O_RDWR] if write else [os.O_RDONLY]):
                fd = os.open(target, flags | os.O_NOFOLLOW)
                stack.callback(os.close, fd)
                self.fds.append((fd, target, flags))
                self.options += ["-add-fd", "fd=%d,set=%d" % (fd, i)]
        need(len(self.fds) == 8, "descriptor pairs")
        self.check(False)

    def check(self, ran):
        import fcntl
        need(ident(self.root, 0o700, True) == self.root_id, "run directory changed")
        for fd, p, kind in self.fds:
            need(fd > 2 and os.path.samestat(os.fstat(fd), p.lstat())
                 and fcntl.fcntl(fd, fcntl.F_GETFL) & os.O_ACCMODE == kind, "media fd changed")
        for src, expected in self.seeds.items():
            need(sha(src) == expected, "source media changed")
        for p,(key, old, mutable, n) in self.paths.items():
            now = sha(p)
            need(ident(p) == key and p.stat().st_size == n, "media identity changed")
            need(now == old or (mutable and ran), "unexpected media write")
            print("MEDIUM", p.name, old, now, flush=True)


def execute(mode, run, media, verify):
    need(mode == "package", "guest launch unavailable during preparation")
    print("PREPARED guest=absent descriptors=8")


def main(executor=execute):
    os.umask(0o077)
    need(__debug__ and sys.flags.isolated and len(sys.argv) == 2, "invocation mode")
    mode = sys.argv[1]
    need(mode in {"package", "simulation"}, "invalid suite")
    env = os.environ
    need(os.geteuid() != 0 and env.get("RUNNER_OS") == "Linux" and env.get("GITHUB_ACTIONS") == "true"
         and env["GITHUB_REPOSITORY"] == "dekayrekords-oss/AIOS" and env["GITHUB_EVENT_NAME"] == "workflow_dispatch"
         and env["GITHUB_WORKSPACE"] == str(ROOT) and SELF.resolve() == SELF
         and Path(env["RUNNER_TEMP"]).is_absolute(), "dedicated host only")
    need(sp.check_output(["git","rev-parse","HEAD"],text=True).strip() == env["SOURCE_SHA"],
         "source mismatch")
    need(sha(TEST / "package.sh") == BUILDER and sha(TEST / "inputs.sha256") == CATALOG, "builder identity")
    need(EMULATOR.is_file() and (EMULATOR.stat().st_uid == 0), "emulator package")
    need(conflict("qemu-system-x86", "") and conflict("test", "/abc/debug/deps/test")
         and conflict("test", "/tmp/release/examples/test") and not conflict("bash", "/usr/bin/bash"),
         "process checks")
    original = sha(SELF)
    need(not os.path.lexists(LOCK), "pre-existing guest lock")
    with lease(LOCK) as verify:
        temp = Path(tempfile.mkdtemp(dir=env["RUNNER_TEMP"], prefix="virtual-"))
        ident(temp, 0o700, True)
        checks(temp)
        verify()
        census("pre-build", temp, 4096)
        sp.run(["bash", str(TEST / "package.sh"), mode],
               env={**env, "RUNNER_TEMP": str(temp)}, check=True)
        verify()
        work = Path((temp/"location").read_text().strip())
        need(work.parent == temp, "build location")
        key = ident(work, 0o700, True)
        verify_tree(work)
        out = work / "output"
        master = out / "base.img"
        ident(master)
        need(master.stat().st_size == 48*1024*1024, "disk length")
        run = Path(tempfile.mkdtemp(dir=temp, prefix="run-"))
        with contextlib.ExitStack() as stack:
            media = Media(stack, run, master)
            census("admission", run, 3072)
            verify()
            executor(mode, run, media, verify)
            verify()
            media.check(mode == "simulation")
        need(ident(work, 0o700, True) == key and sha(SELF) == original, "final binding")
        verify_tree(work)
        print("752 inputs verified after", mode)
    need(not os.path.lexists(LOCK), "lock verification")
    print("CLOSED once=1 owner_verified=true absent=true mode=" + mode)


if __name__ == "__main__":
    try:
        main()
    finally:
        print("LOCK_ABSENT", not os.path.lexists(LOCK), flush=True)
