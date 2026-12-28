"""Run the public AIOS lab image under unprivileged TCG, with no network."""
import base64
import binascii
import contextlib
import hashlib
import json
import os
from pathlib import Path
import re
import select
import signal
import stat
import struct
import subprocess as sp
import sys
import time
import zlib

if not (__debug__ and sys.flags.isolated and sys.dont_write_bytecode):
    raise RuntimeError("isolated run required")
sys.path.insert(0, str(Path(__file__).resolve().parent))
import runner as core
import witness
import observer
import recovery
import probe

need = core.need
PINS = {
    "qemu-system-x86_64": "774bfda7b6e41beece5b3abff3568b08b268e0df126eb3b301c1d533a25f2510",
    "OVMF_CODE_4M.fd": "ad23261d43116abc3747d59a7837fbf578c9586a8993f4eeba064cd07eccb083",
    "OVMF_VARS_4M.fd": "5d2ac383371b408398accee7ec27c8c09ea5b74a0de0ceea6513388b15be5d1e",
    "vision_model.bin": "bb99415fb608103f26834c74dd506599360e7a2540cd64843f762077a14da92a",
    "vision_views.bin": "36821baa22d6703dcd767115db2fb49227bd3ae4fca9a3009b9abb8bce728159",
    "aios-kernel.efi": "cee062fe3ea222eca1772953ea8c5631fd3027f4484ecc063bec1a7b47023fe6",
    "from-fat.efi": "cee062fe3ea222eca1772953ea8c5631fd3027f4484ecc063bec1a7b47023fe6",
    "base.img": "ff6e9caa816c81436a7c19b99038204ff64c40ce38e0eb93b3141d3a2e62a2ff"
}
SOURCE = {
    "probe.py": "03bad089f00240fcd13c6fda6afe2c000899ac487159a648ee50734efd8b4a4e",
    "attention.rs": "1ee378e9373c9d819ee0c0460895501a6571246075a722279ee7b7136d3ba4c9",
    "disk.py": "0e3dc2ce74836a3f32ab065a4e3b4e2cfa637c007d66bf1a784050b2b9d9a51f",
    "recovery.py": "171f04d7f67a24a2b497b29561741de4a4ad57282a2a15735de96307716c1124",
    "observer.py": "5c94d2721dc3813c30c73b34f1263379be68f8a2328130e0f367f9f5727ec052",
    "runner.py": "820a960c45250f2b3b9b773587bf9e1b5275cd14a96b86ffa608e63a1ff6d996",
    "witness.py": "4971ecce6f6c1b189bf30db3efd28178723f12c5efde63d32cd107856491e31d",
    "replay.rs": "5d05a4a37c246b8585e15477a8e5ce431773b6ba16840faebb2723487b1391c3",
}
FAILED = (b"[ONBOARD] refused:", b"[ONBOARD] abort:", b"[ONBOARD] closed clean=false",
          b"[ONBOARD] spawn failed:", b"[ONBOARD] initializer ", b"[PANIC]", b"[FATAL]",
          b"[BOOT] ERROR", b"kernel panic", b"[TEST:FAIL]", b"sched: refused to queue",
          b"paging: failed to map framebuffer", b"[DESKTOP] first frame was not presented",
          b"[DESKTOP] no desktop session this boot", b"elf: map_user error", b"elf: stack map error",
          b"elf: address space error", b"[SCANOUT] transfer refused", b"[SCANOUT] refused",
          b"W^X ambiguous")
CLOSED = b"[ONBOARD] closed clean=true released=true restored=true"
EVIDENCE = []


def bind(work):
    source = work / "revision-f/source"
    out = work / "output"
    files = (core.EMULATOR, *(core.FIRMWARE / x for x in ["OVMF_CODE_4M.fd", "OVMF_VARS_4M.fd"]),
             out / "base.img", out / "from-fat.efi",
             out / "cargo/x86_64-unknown-uefi/release/aios-kernel.efi",
             source / "user/shared/vision_model.bin", source / "kernel/src/desktop/vision_views.bin")
    need(len(files) == len(PINS), "media inventory")
    for path in files:
        need(core.sha(path) == PINS[path.name], "changed " + path.name)
    for name, digest in SOURCE.items():
        need(core.sha(core.TEST / name) == core.sha(work / name) == digest, "test input changed")
    core.verify_tree(work)


def options(media):
    return [str(core.EMULATOR), "-no-user-config", "-machine", "pc", "-accel", "tcg,thread=multi",
            "-S", "-m", "1024", "-smp", "4", "-display", "none", "-vga", "std",
            "-monitor", "none", "-qmp", "stdio", "-serial", "file:serial.log",
            "-rtc", "base=utc,clock=host", "-no-reboot", "-no-shutdown", "-nic", "none",
            "-fw_cfg", "name=opt/aios.boot,string=desktop",
            "-fw_cfg", "name=opt/aios.assistant,string=local-v1",
            "-chardev", "pipe,id=chatpeer,path=chat", "-serial", "chardev:chatpeer",
            "-fw_cfg", "name=opt/aios.motion,string=sim-v1",
            "-fw_cfg", "name=opt/aios.onboard,string=lab-v1",
            "-chardev", "pipe,id=motionsim,path=stop", "-serial", "chardev:motionsim",
            "-fw_cfg", "name=opt/aios.vision,string=rgb-v1",
            "-fw_cfg", "name=opt/aios.scanout,string=page-v1",
            "-chardev", "file,id=vision,path=vision.bin", "-device", "isa-debugcon,iobase=0xe9,chardev=vision",
            "-sandbox", "on,obsolete=deny,elevateprivileges=deny,spawn=deny,resourcecontrol=deny",
            *media.options,
            "-drive", "if=pflash,format=raw,readonly=on,file=/dev/fdset/1",
            "-drive", "if=pflash,format=raw,file=/dev/fdset/2",
            "-drive", "file=/dev/fdset/3,format=raw,if=ide",
            "-device", "virtio-blk-pci,drive=blk0",
            "-drive", "if=none,id=blk0,file=/dev/fdset/4,format=raw",
            "-device", "virtio-blk-pci,drive=blkro",
            "-drive", "if=none,id=blkro,file=/dev/fdset/5,format=raw,readonly=on"]


class Screen:
    """Keep display conversion on QMP but move filesystem I/O out of it."""
    SIZE = 16 + 3*1280*800
    SET = 6
    HEADER = b"P6\n1280 800\n255\n"

    def __init__(self, stack):
        import fcntl
        # The monitor duplicates the O_WRONLY descriptor. It shares that
        # descriptor's offset. The observer reads via a separate description.
        self.mem = os.memfd_create("scanout", os.MFD_CLOEXEC | os.MFD_ALLOW_SEALING)
        stack.callback(os.close, self.mem)
        os.fchmod(self.mem, 0o600)
        # QEMU opens a screenshot with O_TRUNC even for a descriptor set.
        # Only this empty anonymous output can be truncated, never a disk.
        mask = fcntl.F_SEAL_SEAL
        fcntl.fcntl(self.mem, fcntl.F_ADD_SEALS, mask)
        self.fd = os.open("/proc/self/fd/%d" % self.mem, os.O_WRONLY | os.O_CLOEXEC)
        stack.callback(os.close, self.fd)
        st = os.fstat(self.mem)
        need(self.fd > 2 and os.path.samestat(st,os.fstat(self.fd)) and
             stat.S_ISREG(st.st_mode) and st.st_nlink == 0 and st.st_uid == os.getuid()
             and stat.S_IMODE(st.st_mode) == 0o600, "private scanout")
        need(fcntl.fcntl(self.fd, fcntl.F_GETFL) & os.O_ACCMODE == os.O_WRONLY
             and fcntl.fcntl(self.fd, fcntl.F_GET_SEALS) == mask, "scanout descriptor")
        self.st = st
        self.pending = []
        self.times = []

    def controls(self):
        def reject():
            try:
                self.take()
            except RuntimeError:
                return
            raise AssertionError("incomplete frame accepted")
        self.reset()
        reject()
        need(os.write(self.fd, self.HEADER) == len(self.HEADER), "test header")
        reject()
        self.reset()
        need(os.write(self.fd, bytes(self.SIZE)) == self.SIZE, "test blank")
        reject()
        self.reset()
        pixels = self.HEADER + b"\x01\x02\x03"*(1280*800)
        need(os.write(self.fd, pixels) == self.SIZE and self.take() == pixels, "scanout roundtrip")
        self.reset()
        reject()
        print("SCANOUT_TEST full=1 refused=4", flush=True)

    def report(self):
        ns = sorted(d for _,_,d in self.times)
        need(len(ns)==171 and min(ns)>0 and all(t<=s for t,s,_ in self.times)
             and all(a[1]<b[0] for a,b in zip(self.times,self.times[1:])), "snapshot sequence")
        print("SCREEN_IO count",len(ns),"median_ns",ns[85],"p95_ns",ns[162],
              "max_ns",ns[-1],"over_period",sum(d>=4_000_000 for d in ns),flush=True)

    def reset(self):
        need(os.path.samestat(self.st, os.fstat(self.fd))
             and os.lseek(self.fd, 0, os.SEEK_SET) == 0, "rewind scanout")

    def take(self):
        need(os.path.samestat(self.st, os.fstat(self.mem))
             and os.fstat(self.fd).st_size == self.SIZE
             and os.lseek(self.fd, 0, os.SEEK_CUR) == self.SIZE, "incomplete display write")
        data = os.pread(self.mem, self.SIZE, 0)
        need(len(data)==self.SIZE and data.startswith(self.HEADER), "bad scanout")
        return data


class Monitor:
    def __init__(self, proc):
        self.proc = proc
        self.pending = b""
        self.seq = 0
        self.started = time.monotonic()
        self.until = self.started + 200

    def read(self, limit):
        while b"\n" not in self.pending:
            wait = limit - time.monotonic()
            need(wait > 0 and select.select([self.proc.stdout], [], [], wait)[0], "QMP timeout")
            data = os.read(self.proc.stdout.fileno(), 32768)
            need(data and len(self.pending) < 1 << 19, "QMP ended")
            self.pending += data
        row, self.pending = self.pending.split(b"\n", 1)
        return json.loads(row)

    def command(self, name, **params):
        self.seq += 1
        req = dict(execute=name, id=self.seq)
        if params:
            req["arguments"] = params
        payload = json.dumps(req).encode() + b"\n"
        need(os.write(self.proc.stdin.fileno(), payload) == len(payload), "QMP write")
        limit = min(self.until, time.monotonic() + 6)
        while True:
            rec = self.read(limit)
            if "event" in rec:
                need(rec["event"] not in {"GUEST_PANICKED", "BLOCK_IO_ERROR", "WATCHDOG"}, "bad event")
                continue
            if name == "screendump" and "error" in rec:
                print("SNAPSHOT_FAILED",re.sub("[^a-zA-Z0-9 .:/_-]", " ",str(rec["error"])[:180]),flush=True)
            need(rec.get("id") == self.seq and "return" in rec, "QMP command " + name)
            return rec["return"]

    def start(self):
        greeting = self.read(time.monotonic() + 8)
        need("QMP" in greeting, "QMP greeting")
        self.command("qmp_capabilities")
        need(not self.command("query-kvm")["enabled"], "TCG required")
        need(self.command("query-status")["status"] == "prelaunch", "prelaunch")
        cpus = self.command("query-cpus-fast")
        need(sorted(c["cpu-index"] for c in cpus) == list(range(4)), "cpu topology")
        need(len({c["thread-id"] for c in cpus}) == 4, "MTTCG workers")
        print("TCG virtual_cpus=4 threads=4 network=none COM2=GGUF_fixture", flush=True)
        self.command("cont")
        need(self.command("query-status")["running"], "resume state")


def faults(raw):
    base = raw.lower()
    for msg in FAILED:
        need(msg.lower() not in base, "guest failure " + msg.decode())


def retire(run):
    raw = (run / "serial.log").read_bytes()
    faults(raw)
    cpus = re.findall(rb"\[SMP\]\s+cpu(\d+): apic_id=(\d+) state=(?:online|parked) init_count=1 ", raw)
    need(sorted(cpus) == [(b"0", b"0"), (b"1", b"1"), (b"2", b"2"), (b"3", b"3")], "smp inventory")
    for phrase in (b"[TEST:PASS] smp cpus=4 verdict=1", b"[VISION] ready mask=8 image_pages=4",
                   b"[VISION] rgb-v1 selected", b"[ONBOARD] running screen=0 ctrl_mask=2 model_mask=4 reserved=2",
                   b"[SCANOUT] page-v1 attached 1280x800x32 hidden=3", b"[SCANOUT] flip=1 page=1",
                   b"[DESKTOP] boot screen=1280x800", b"[ONBOARD] invalid=0 double=0 concurrent=0 ",
                   *[b"[CPU] CPU%d scheduling (Gate 5A)" % n for n in (1, 2, 3)], CLOSED):
        need(phrase in raw, "guest marker " + phrase.decode())
    pairs = re.findall(rb"\[ONBOARD\] reaped lane=(\d) pid=\d+ rc=0 mask=(\d+) last=(\d+) moves=0 ", raw)
    need(sorted(pairs) == [(b"0", b"2", b"1"), (b"1", b"4", b"2"), (b"2", b"8", b"3")], "lane retirement")
    flips = [(int(n), int(page)) for n, page in re.findall(rb"\[SCANOUT\] flip=(\d+) page=(\d+)", raw)]
    expected = [(n, 1 + (n-1)%3) for n in [1,2,3] + [1 << k for k in range(2, 30)]]
    need(len(flips) >= 5 and flips == expected[:len(flips)] and
         raw.count(b"[SCANOUT]") == 1+len(flips), "page readbacks")
    print("BOOT desktop=1280x800 cpus=4 masks=2,4,8 min_flips=%d reaped=3 closed=true" % flips[-1][0])
    report = re.search(rb"\[ONBOARD\] ticks=(\d+) start=(\d+) last=(\d+) skipped=(\d+) holds=(\d+) moving=(\d+) over20=(\d+) interval_max=(\d+)", raw)
    n, begin, end, lose, holds, moving, long, longest = map(int, report.groups())
    policy = re.search(rb"\[ONBOARD\] applied_max=(\d+) cap=(\d+) tick_limit=(\d+)", raw)
    old, limit, ticks = map(int, policy.groups())
    tally = json.loads(re.search(rb"\[ONBOARD\] release=(\[[0-9, ]+\])", raw)[1])
    need(len(tally) == 15 and sum(tally[3:6]) == lose and tally[6]+tally[14] <= n and
         tally[7] <= lose and tally[8] <= n and tally[9] <= lose, "release counters")
    need(n > 1000 and end > begin > 0 and moving > 100 and 0 < old <= limit == 8000000 and ticks == 2,
         "release or applied age")
    print("MOTION ticks", n, "missed", lose, "holds", holds, "moving", moving, "over20", long,
          "max_ns", longest, "applied_ns", old, "measured_hz", round((n-1)*1e9/(end-begin), 3), flush=True)


def exercise(run, vm, observer_tap, verify, chat):
    vm.start()
    original = [24, 42, 49, 71, 114, 150, 216, 235, 242, 270, 298, 327, 364, 406,
                    439, 508, 560, 620, 624, 629, 679, 687, 695, 704,
                    807, 827, 850, 880, 958, 973, 990, 1000, 1100, 1115, 1140, 1180,
                    1370, 1390, 1410, 1440, 1615, 1630, 1650, 1660, 1676, 1690,
                    1763, 1780, 1810, 1830, 1850, 1943, 1947, 1953, 1960, 1980, 1989, 1994, 1997, 2060]
    windows = [(28,315), (322,350), (382,530), (560,629), (677,708), (805,880),
               (955,1000), (1100,1250), (1370,1470), (1615,1690), (1763,1850), (1943,2112)]
    targets = iter(sorted(set(original).union(*(range(a,b,11) for a,b in windows))))
    target = next(targets)
    ending = None
    shots = seq = report = 0
    with (run/"vision.bin").open("rb") as feed:
        buf = b""
        while True:
            now = time.monotonic()
            need(now < vm.until - 7 and vm.proc.poll() is None, "guest runtime bound")
            data = (run/"serial.log").read_bytes()
            need(len(data) < 24*1024*1024, "serial size")
            faults(data)
            if not observer_tap.starting and seq >= 3 and b"[ONBOARD] armed=" in data:
                print("LIVE camera", seq, "wall", round(now-vm.started,3), flush=True)
                observer_tap.start()
            observer_tap.check()
            if ending is not None:
                need(now < ending, "stop deadline")
                if CLOSED in data:
                    break
            else:
                need(CLOSED not in data, "early closure")
            buf += feed.read(65536)
            while len(buf) >= 6:
                need(buf[:4] == b"EYE1", "camera stream framing")
                n = (1 + buf[5]) * 8
                if n > len(buf):
                    break
                row, buf = buf[:n], buf[n:]
                need(binascii.crc_hqx(row[:-2], 65535) == int.from_bytes(row[-2:], "little"), "stream CRC")
                if row[4:5] == b"C":
                    seq = int.from_bytes(row[6:14], "little")
            if (not report and seq) or seq >= report + 360:
                print("EXPOSURE", seq, "wall", round(now-vm.started, 3), flush=True)
                report = seq
            snapshot = observer_tap.live.last
            sample = snapshot[0]
            chat.probe.update(observer_tap.joints, snapshot)
            chat.poll(seq,sample)
            chat.drive(vm,seq)
            # Delay only the archive cursor during the three successful
            # questions. Never delay a credit, key or control release.
            if chat.sent in (2, 4, 6) and chat.keys == ["ret"]:
                observer_tap.challenge = chat.sent
            if seq and seq >= target:
                verify()
                p = run / ("sim%04d.ppm" % target)
                need(not os.path.lexists(p), "display output exists")
                vm.screen.reset()
                before = time.monotonic_ns()
                vm.command("screendump", filename="/dev/fdset/%d" % Screen.SET)
                vm.screen.times.append((target, seq, time.monotonic_ns()-before))
                need(len(vm.screen.pending) < 171, "capture count")
                snapshot = vm.screen.take()
                chat.picture(snapshot,seq)
                vm.screen.pending.append((p, snapshot))
                shots += 1
                while target <= seq:
                    target = next(targets, 1 << 40)
            if seq >= 2118 and not observer_tap.delay_tail.is_set():
                # Roughly 100 control periods before the unchanged stop.
                need(shots == 171, "last screen capture not complete")
                observer_tap.delay_tail.set()
            if seq >= 2130 and ending is None:
                observer_tap.retire()
                ending = time.monotonic() + 9
                print("STOP once=1 frame", seq, "captures", shots, flush=True)
            time.sleep(0.027 if not seq or target-seq > 3 else 0.012)


def operate(run, media, verify, built):
    flags = os.O_NONBLOCK | os.O_RDWR | os.O_NOFOLLOW
    env = {"PATH": "/usr/bin:/bin", "HOME": str(run), "TMPDIR": str(run), "LC_ALL": "C", "TZ": "UTC"}
    with contextlib.ExitStack() as stack:
        pipes = []
        for part in ("stop.in", "stop.out", "chat.in", "chat.out"):
            p = run / part
            os.mkfifo(p, 0o600)
            fd = os.open(p, flags)
            stack.callback(os.close, fd)
            st = os.fstat(fd)
            need(stat.S_ISFIFO(st.st_mode) and stat.S_IMODE(st.st_mode) == 0o600 and
                 os.path.samestat(st, p.lstat()) and st.st_uid == os.getuid(), "fifo identity")
            pipes.append(fd)
        records = {}
        for name in ("serial.log", "vision.bin"):
            p = run / name
            core.put(p, b"")
            records[p] = core.ident(p)
        err = stack.enter_context((run / "qemu.stderr").open("xb", buffering=0))
        records[run / "qemu.stderr"] = core.ident(run / "qemu.stderr")
        observer.controls()
        observer_tap = observer.Tap(*pipes[:2])
        work=Path((run.parent / "location").read_text().strip())
        chat=recovery.Fixture(*pipes[2:],run,work / "revision-f/source")
        stack.callback(chat.check)
        stack.callback(observer_tap.close)
        chat.probe=stack.enter_context(probe.start(run,env,built))
        media.check(False)
        verify()
        core.census("launch", run, 3072)
        verify()
        with contextlib.ExitStack() as test_stack:
            Screen(test_stack).controls()
        screen = Screen(stack)
        inherited = tuple(f for f, _, _ in media.fds) + (screen.fd,)
        need(len(set(inherited)) == len(inherited) and screen.mem not in inherited, "screen mapping")
        launch = options(media) + ["-add-fd", "fd=%d,set=%d" % (screen.fd, Screen.SET)]
        core.put(run / "started", b"one\n")
        child = sp.Popen(launch, cwd=run, env=env, pass_fds=inherited,
                         close_fds=True, start_new_session=True, stdin=sp.PIPE, stdout=sp.PIPE, stderr=err,
                         bufsize=0)
        vm = Monitor(child)
        vm.screen = screen
        quit_ack = False
        handle = None
        try:
            handle = os.pidfd_open(child.pid)
            stack.callback(os.close, handle)
            need(os.path.samefile("/proc/%d/exe" % child.pid, core.EMULATOR), "owned process")
            exercise(run, vm, observer_tap, verify, chat)
        finally:
            if child.poll() is None:
                try:
                    vm.until = time.monotonic() + 4
                    vm.command("quit")
                    quit_ack = True
                except (OSError, RuntimeError, ValueError):
                    print("QMP quit failed", flush=True)
            try:
                rc = child.wait(timeout=6)
            except sp.TimeoutExpired:
                # Only the child created above, using the retained process descriptor.
                need(handle is not None, "missing child handle")
                signal.pidfd_send_signal(handle, signal.SIGKILL)
                rc = child.wait(timeout=5)
            child.stdin.close()
            child.stdout.close()
            print("REAP status", rc, "qmp_quit", quit_ack,
                  "wall", round(time.monotonic()-vm.started, 3), flush=True)
            need(not Path("/proc", str(child.pid)).exists(), "process still present")
            verify()
            for p, key in records.items():
                need(core.ident(p) == key, "private output identity")
                print("OUTPUT", p.name, p.stat().st_size, core.sha(p))
            media.check(True)
            bind(Path((run.parent / "location").read_text().strip()))
            txt = (run / "qemu.stderr").read_bytes()
            if txt:
                print("QEMU diagnostics", re.sub(rb"[^a-zA-Z0-9 ,_.:=/-]", b" ", txt[:500]).decode())
            log = (run / "serial.log").read_bytes()
            for row in log.splitlines():
                if row.startswith((b"[DESKTOP] boot screen=", b"[ONBOARD]", b"[VISION]", b"[PANIC]",
                                   b"[FATAL]", b"[SCANOUT]", b"[TEST:FAIL]", b"[BOOT] ERROR")):
                    print("SERIAL", re.sub(rb"[^a-zA-Z0-9 ,_:.=/%()\[\]-]", b" ", row[:230]).decode())
        need(rc == 0 and quit_ack and not txt, "clean QMP retirement")
        retire(run)
        need(len(screen.pending) == 171, "missing captures")
        for path, snapshot in screen.pending:
            core.put(path, snapshot)
            need(path.stat().st_size == 3072016, "unexpected dimensions")
        screen.pending.clear()
        screen.report()
        chat.verify(observer_tap.joints)
        return observer_tap, chat.answers


def simulate(mode, run, media, verify):
    need(mode == "simulation" and not EVIDENCE, "simulation only")
    work = Path((run.parent / "location").read_text().strip())
    need(work.parent == run.parent, "shared work parent")
    bind(work)
    verify()
    core.census("witness-compiler", run, 3072)
    exe = work / "output/replay"
    need(not os.path.lexists(exe), "new witness")
    sp.run(["rustc", "--edition=2021", "-O", "-C", "overflow-checks=on", "-Dwarnings", "replay.rs",
            "-o", str(exe)], cwd=work, check=True, timeout=70)
    key = core.ident(exe, 0o700), core.sha(exe)
    bind(work)
    built=probe.prepare(work,run,bind,verify)
    observer.grid_controls()
    audit_data, answers = operate(run, media, verify, built)
    verify()
    core.census("replay", run, 3072)
    need(key == (core.ident(exe, 0o700), core.sha(exe)), "replay binary changed")
    sp.run([str(exe), "vision.bin", "rows", "complete"], cwd=run, check=True, timeout=60)
    core.ident(run / "rows")
    print("WITNESS", key[1], core.sha(run / "rows"), flush=True)
    observer.audit(run, audit_data)
    rgb = witness.validate(run, work / "revision-f/source", answers, audit_data.joints)
    verify()
    bind(work)
    print("GRID_VERDICT", "ZERO" if audit_data.zero_grid else "MISSED", flush=True)
    EVIDENCE.append((rgb, audit_data.zero_grid))


def main():
    try:
        core.main(simulate)
    finally:
        print("LOCK_ABSENT", not os.path.lexists(core.LOCK), flush=True)
    need(len(EVIDENCE) == 1 and not os.path.lexists(core.LOCK), "no display proof")
    raw, zero = EVIDENCE[0]
    need(len(raw) == 1280*800*3, "RGB extent")
    payload = zlib.compress(raw, 9)
    need(len(payload) <= 125000 and zlib.decompress(payload) == raw, "visual fixture limit")
    encoded = base64.b64encode(payload).decode("ascii")
    print("RGB_SHA", hashlib.sha256(raw).hexdigest(), len(encoded))
    for i in range(0, len(encoded), 1800):
        print("RGB_TEST", i, encoded[i:i+1800])
    # The mission and observer must retire before a timing fault fails CI.
    need(zero, "control release missed its absolute four millisecond window")
    print("SIMULATION_CHECKED synthetic_only=true hardware=false hosted=true", flush=True)


if __name__ == "__main__":
    main()
