"""Fresh public host-only keyboard and desktop verification. Never run a guest."""
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess as sp
import sys
from unittest.mock import patch

BASE = "9edccdf791b7f89b0e2f1f5946e7e2e01acfe00879acec948d24271a6559c6e8"
SCRIPT = "tests/robot-stability/desktop_host.py"
HOST = "x86_64-unknown-linux-gnu"
ROOT = Path.cwd()
PROOF = Path(os.environ["PROOF"])
TARGET = PROOF / "target"


def need(ok, msg):
    if not ok:
        raise RuntimeError(msg)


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


def identity(path):
    s = path.lstat()
    need(path == path.resolve() and stat.S_ISDIR(s.st_mode) and s.st_uid == os.geteuid()
         and stat.S_IMODE(s.st_mode) == 0o700, "private target")
    return s.st_dev, s.st_ino


def read(path):
    s = path.lstat()
    need(path.resolve() == path and stat.S_ISREG(s.st_mode) and s.st_nlink == 1, "invalid file")
    return path.read_bytes()


def sha(data):
    return hashlib.sha256(data).hexdigest()


def git(*args):
    return sp.check_output(["git", "--no-optional-locks", *args])


def compare(files, expected):
    text = "".join(sha(read(path)) + "  " + name + "\n" for name, path in files)
    need(sha(text.encode()) == expected, "changed source")


def selection(names, count):
    need(count > 0 and len(set(names)) == len(names) == count, "invalid group")


def policy(mode):
    need(mode == "host" and os.environ["RUNNER_ENVIRONMENT"] == "github-hosted"
         and os.environ["RUNNER_OS"] == "Linux" and os.geteuid() != 0, "host only")


def before(ids, pin):
    policy("host")
    need(TARGET == Path(os.environ["CARGO_TARGET_DIR"]), "target override")
    need(ids == (identity(PROOF), identity(TARGET)), "identity drift")
    need(git("rev-parse", "HEAD").decode().strip() == os.environ["SOURCE_SHA"], "head mismatch")
    need(not git("status", "--porcelain", "--untracked-files=all"), "unexpected input")
    files = sorted(git("ls-files", "-z").decode().split("\0")[:-1])
    need(len(files) == len(set(files)) == 1041 and SCRIPT in files, "source count")
    receipt = "tests/robot-stability/desktop_receipt.py"
    need(receipt in files and sha(read(ROOT / receipt)) == os.environ["RECEIPT_PIN"], "receipt drift")
    compare(((name, ROOT / name) for name in files if name not in (SCRIPT, receipt)), BASE)
    need(sha(read(ROOT / SCRIPT)) == pin, "checker drift")


def admission_controls():
    refused = []

    def refusal(tag, fn, message):
        try:
            fn()
        except RuntimeError as exc:
            need(str(exc) == message, "wrong refusal")
            refused.append(tag)
        else:
            raise RuntimeError("missing refusal " + tag)

    example = PROOF / "synthetic"
    clean = b"frozen bytes\n"
    example.open("xb").close()
    example.write_bytes(clean)
    bound = sha((sha(clean)+"  fixture\n").encode())
    items = [("fixture", example)]
    compare(items, bound)
    with example.open("r+b") as f:
        f.seek(1)
        f.write(b"x")
    refusal("changed-byte", lambda: compare(items, bound), "changed source")
    refusal("empty-test", lambda: selection([], 0), "invalid group")
    refusal("hardware", lambda: policy("physical"), "host only")
    refusal("guest", lambda: policy("virtual"), "host only")

    p, uid = os.getpid(), os.geteuid()
    me = f"{p} 0 {uid} R python3 {os.path.realpath(sys.executable)}\n"
    controls = [("unresolved", "odd -", "unresolved workload"),
                ("guest-conflict", "qemu-system-x86 /usr/bin/qemu-system-x86_64", "conflicting compiler, test or emulator"),
                ("compiler", "rustc /usr/bin/rustc", "conflicting compiler, test or emulator"),
                ("test", "opaque /job/release/deps/opaque", "conflicting compiler, test or emulator"),
                ("example", "opaque /job/debug/examples/opaque", "conflicting compiler, test or emulator")]
    for tag, record, message in controls:
        with patch.object(sp, "check_output", return_value=me+f"{p+1} 0 {uid} S {record}\n"):
            refusal(tag, lambda: census("synthetic", PROOF, 4096), message)
    with patch.object(sp, "check_output", return_value=me), patch.object(os, "getloadavg", return_value=(8, 0, 0)):
        refusal("high-load", lambda: census("synthetic", PROOF, 4096), "capacity admission refused")
    print("HOST_REFUSALS", len(refused), " ".join(refused), "builds=0", flush=True)


def names(path, prefix=""):
    source = read(ROOT / path).decode()
    tests = re.findall(r"#\[test\]\s+fn (\w+)\(", source)
    need(len(tests) == source.count("#[test]") and "#[ignore" not in source, "unparsed tests")
    return [prefix + name for name in tests]


def main():
    need(sys.argv[1:] == ["host"] and sys.flags.isolated and sys.dont_write_bytecode, "mode")
    policy("host")
    os.umask(0o077)
    ids = (identity(PROOF), identity(TARGET))
    pin = sha(read(ROOT / SCRIPT))
    need(pin == os.environ["HOST_SCRIPT_PIN"], "host script pin")
    need(not any(TARGET.iterdir()), "occupied target")
    print("HOST_BINDING", os.environ["SOURCE_SHA"], BASE, pin, ids, flush=True)
    before(ids, pin)
    admission_controls()
    guarded = []
    totals = {}

    def run(label, argv, executable=None, echo=False):
        need(re.fullmatch("[a-z0-9-]+", label) and label not in guarded, "duplicate step")
        before(ids, pin)
        census(label, PROOF, 4096)
        if executable:
            need(sha(read(Path(argv[0]))) == executable, "wrong binary")
        path = PROOF / (label + ".log")
        with path.open("xb") as out:
            need(stat.S_IMODE(os.fstat(out.fileno()).st_mode) == 0o600, "log mode")
            child = sp.run(argv, cwd=ROOT, stdin=sp.DEVNULL, stdout=out, stderr=sp.STDOUT)
        before(ids, pin)
        if executable:
            need(sha(read(Path(argv[0]))) == executable, "executable changed")
        raw = read(path)
        log = raw.decode()
        print("HOST_STEP", label, "exit", child.returncode, "sha", sha(raw), flush=True)
        if child.returncode or echo:
            print(log[-10000:] if child.returncode else log, flush=True)
        need(child.returncode == 0, "failed " + label)
        guarded.append(label)
        return log

    def compile_tests(label, project, args):
        data = run(label, ["cargo", "test", "--frozen", "-j1", "--no-run",
                           "--message-format=json", "-p", project, *args])
        found = {}
        diagnostics = 0
        for line in data.splitlines():
            if not line.startswith("{"):
                continue
            row = json.loads(line)
            if row.get("reason") == "compiler-message":
                diagnostics += row["message"]["level"] == "warning"
            if row.get("reason") != "compiler-artifact" or not row["executable"] or not row["profile"]["test"]:
                continue
            exe = Path(row["executable"])
            case = row["target"]["name"]
            need(exe.parent == TARGET / "debug/deps" and case not in found, "unexpected executable")
            found[case] = (exe, sha(read(exe)))
        print("HOST_COMPILE", label, "products", len(found), "warning_messages", diagnostics, flush=True)
        return found

    def check(label, pair, expected, count, complete=False):
        selection(expected, count)
        exe, digest = pair
        log = run(label, [str(exe), "--test-threads=1", "--exact", *sorted(expected)], digest, True)
        actual = re.findall(r"^test (\S+) \.\.\. ok$", log, re.M)
        result = re.findall(r"^test result: ok\. (\d+) passed; 0 failed; 0 ignored; 0 measured; (\d+) filtered out;", log, re.M)
        need(sorted(actual) == sorted(expected) and len(result) == 1 and int(result[0][0]) == count,
             "test identities or counts")
        filtered = int(result[0][1])
        need(not complete or not filtered, "unexpected filtered tests")
        totals[label] = [count, filtered]
        print("HOST_GROUP", label, count, filtered, digest, flush=True)

    verdict = run("judge", ["bash", "scripts/desktop-smoke.sh", "--self-test"], echo=True)
    need(len(re.findall(r"^test_\w+ .* \.\.\. ok$", verdict, re.M)) == 10
         and re.search(r"^Ran 10 tests in .+\n\nOK\n\[self-test\] PASS\n\Z", verdict, re.M),
         "judge counts")
    run("fetch", ["cargo", "fetch", "--locked", "--target", HOST])
    kbd = compile_tests("build-kbd", "aios-ps2kbd", ["--lib", "--tests"])
    groups = {"controls": 8, "edit": 15, "latency": 1, "pressure": 3,
              "recovery": 6, "semantics": 9, "timing": 6}
    need(set(kbd) == {"aios_ps2kbd", *groups}, "keyboard products")
    kpath = Path("drivers/ps2kbd")
    unit = sum((names(kpath / "src" / (m + ".rs"), m + "::tests::") for m in ("events", "mouse")), [])
    check("kbd-lib", kbd["aios_ps2kbd"], unit, 13, True)
    for group, count in groups.items():
        check("kbd-"+group, kbd[group], names(kpath / "tests" / (group+".rs")), count, True)
    xtask = compile_tests("build-xtask", "xtask", ["--bin", "xtask"])
    need(set(xtask) == {"xtask"}, "xtask product")
    x = xtask["xtask"]
    for module, count in [("i8042_fail_host",10), ("bootcfg_tests",15), ("desktop_tests",129),
                          ("desktop_preview",42), ("assistant_tests",38), ("llm_start_gate_tests",4)]:
        cases = names("xtask/src/" + module + ".rs")
        if module == "i8042_fail_host":
            cases = ["included::"+c for c in cases]
        if module == "desktop_preview":
            cases = [("tests::" if n < 28 else "launcher_tests::")+c for n,c in enumerate(cases)]
        check(module.replace("_","-"), x, [module+"::"+c for c in cases], count)
    need(len(totals) == 14 and sum(t[0] for t in totals.values()) == 299 and len(guarded) == 18, "incomplete run")
    before(ids, pin)
    print("HOST_SUITE steps=18 judge=10 rust=299 failed=0 ignored=0", json.dumps(totals, sort_keys=True))


if __name__ == "__main__":
    main()
