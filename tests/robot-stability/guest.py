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
import socket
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
import display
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
    "aios-kernel.efi": "81256052ee413a4449123c8dd69fd656ba08b5282c26836514aa1298f079b63b",
    "from-fat.efi": "81256052ee413a4449123c8dd69fd656ba08b5282c26836514aa1298f079b63b",
    "base.img": "1eba077e848fa504e15943d38f0c2a360ee529ebc300196dfa4433f95855525c"
}
SOURCE = {
    "display.py": "3bf7801e9b418b20b2217ce4e01b426dbf77b2691eb9305697b127a60d73d12e",
    "probe.py": "03bad089f00240fcd13c6fda6afe2c000899ac487159a648ee50734efd8b4a4e",
    "attention.rs": "1ee378e9373c9d819ee0c0460895501a6571246075a722279ee7b7136d3ba4c9",
    "disk.py": "0e3dc2ce74836a3f32ab065a4e3b4e2cfa637c007d66bf1a784050b2b9d9a51f",
    "recovery.py": "171f04d7f67a24a2b497b29561741de4a4ad57282a2a15735de96307716c1124",
    "observer.py": "4e40d08ddad9d812c3b78d9589c929490c6ac7e587eacd2b9314cb449b576af4",
    "runner.py": "f85ac3fb5cb907bc5091d8b58f518d18f84ad165e905046b80aa61a52e52afb0",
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


def options(media, monitor):
    return [str(core.EMULATOR), "-no-user-config", "-machine", "pc", "-accel", "tcg,thread=multi",
            "-S", "-m", "1024", "-smp", "4", "-display", "dbus,p2p=on,gl=off", "-vga", "std",
            "-monitor", "none",
            "-chardev", f"socket,id=control,fd={monitor},server=off",
            "-mon", "chardev=control,mode=control", "-serial", "file:serial.log",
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


def core_layout(allowed):
    cores = {}
    for n in sorted(allowed):
        p = Path("/sys/devices/system/cpu/cpu%d/topology" % n)
        pkg = int((p/"physical_package_id").read_text())
        cid = int((p/"core_id").read_text())
        peers = (p/"thread_siblings_list").read_text().strip()
        need(pkg >= 0 and cid >= 0 and re.fullmatch(r"[0-9,-]{1,192}",peers), "processor topology")
        cores[n] = (pkg,cid)
        print("CPU_CORE logical", n, "package",pkg, "core",cid, "peers",peers,flush=True)
    return cores


def job_pressure():
    path=Path("/sys/fs/cgroup/cpu.stat")
    if not path.is_file():
        return None
    stat = dict(row.split() for row in path.read_text().splitlines())
    return tuple(int(stat[k]) for k in ("nr_periods","nr_throttled","throttled_usec")) if "nr_throttled" in stat else None


def host_counts(mask, raw):
    rows = raw.splitlines()
    need(rows and rows[0] in ("version 15", "version 16", "version 17"), "unknown scheduler format")
    result = {}
    for line in rows[1:]:
        fields = line.split()
        if not fields or not re.fullmatch(r"cpu[0-9]+", fields[0]):
            continue
        cpu = int(fields[0][3:])
        if cpu not in mask:
            continue
        need(cpu not in result and len(fields) == 10 and all(x.isdecimal() for x in fields[1:]),
             "invalid scheduler counters")
        result[cpu] = tuple(map(int, fields[7:10]))
    need(set(result) == mask, "scheduler membership")
    return result


def lane_cost(samples):
    score = [0, 0, 0]
    for left, right in zip(samples, samples[1:]):
        run, waiting, slices = (b-a for a, b in zip(left, right))
        need(min(run, waiting, slices) >= 0, "scheduler counters went backwards")
        score[0] = max(score[0], run + waiting)
        score[1] += run + waiting
        score[2] += slices
    return tuple(score)


def lane_survey(allowed):
    # Read aggregate counters for the job's allowed processors once. The
    # mission uses the chosen masks throughout, even if the host gets busier.
    history = {cpu: [] for cpu in allowed}
    t = time.monotonic_ns()
    for index in range(13):
        if index:
            time.sleep(0.100)
        counts = host_counts(allowed, Path("/proc/schedstat").read_text())
        for cpu, record in counts.items():
            history[cpu].append(record)
    print("SURVEY_TIME", time.monotonic_ns()-t, flush=True)
    scores = {}
    for cpu in sorted(allowed):
        rows = history[cpu]
        scores[cpu] = lane_cost(rows)
        deltas = [[b-a for a,b in zip(previous,current)] for previous,current in zip(rows,rows[1:])]
        print("SURVEY_CPU", cpu, *scores[cpu], json.dumps(deltas, separators=(",",":")), flush=True)
    return scores


def survey_controls():
    row = "cpu4 0 0 0 0 0 0 12 13 14"
    for v in (15,16,17):
        assert host_counts({4}, "version %d\n%s\n" % (v,row)) == {4:(12,13,14)}
    for bad in ("version 88\n"+row, "version 16", "version 17\n"+row+"\n"+row,
                "version 17\n"+row[:-3], "version 17\n"+row+" 1",
                "version 16\n"+row.replace("13", "-1")):
        try:
            host_counts({4}, bad)
        except RuntimeError:
            continue
        raise AssertionError("invalid CPU record accepted")
    for col in range(3):
        smaller = [7,7,7]
        smaller[col] -= 1
        try:
            lane_cost([(7,7,7),smaller])
        except RuntimeError:
            continue
        raise AssertionError("decreasing CPU counter")
    assert lane_cost([(0,1,2),(1,4,6),(9,11,17)]) == (15,19,15)
    import itertools
    cpus = {0,1,2,3}
    n = 0
    for ids in ((0,1,0,1), (0,0,1,1), (2,3,3,2), (0,1,2,3)):
        for order in itertools.permutations(sorted(cpus)):
            rank = {cpu:(a,10,2) for a,cpu in enumerate(order)}
            shared, lanes = placement(cpus, {cpu:(0,ids[cpu]) for cpu in cpus}, rank)
            c = order[0]
            d = next(cpu for cpu in order if ids[cpu] != ids[c])
            assert lanes[1]=={c} and lanes[0]=={d}
            assert set.union(*lanes)==cpus and shared==cpus-{c,d}
            assert all(len(lane)==1 for lane in lanes)
            shared, lanes = placement(cpus, {cpu:(0,ids[cpu]) for cpu in cpus}, rank, True)
            c = next(cpu for cpu in order if cpu != 0)
            d = next(cpu for cpu in order if ids[cpu] != ids[c])
            assert lanes[1]=={c} and lanes[0]=={d}
            assert set.union(*lanes)==cpus and shared==cpus-{c,d}
            assert all(len(lane)==1 for lane in lanes)
            n += 1
    assert n == 96
    print("SURVEY_CONTROLS layouts=96 malformed=6 reversed=3", flush=True)


def placement(allowed, layout=None, scores=None, reserve_boot=False):
    mask = set(allowed)
    need(len(mask) >= 4 and all(type(v) is int and v >= 0 for v in mask),
         "four permitted logical CPUs required")
    # Four independent TCG workers. Do not place our TCG I/O, display
    # listener or protocol peers on either the controller or desktop CPU.
    allowed = sorted(mask)
    if layout is None:
        layout = {n:(0,n) for n in allowed}
    need(set(layout)==mask, "incomplete core list")
    if scores is None:
        scores = {cpu:(0,0,0) for cpu in mask}
    need(set(scores)==mask, "incomplete CPU survey")
    cost = lambda cpu: (scores[cpu], -cpu)
    # A short quiet preflight does not exclude later housekeeping on
    # Linux's boot CPU. Keep that CPU eligible for the other three lanes.
    eligible = (mask-{0}) if reserve_boot else mask
    ctrl = min(eligible,key=cost)
    # Separate the two busy loops. If there are just two SMT cores, put
    # the sensor that sleeps between exposures beside the controller.
    desktop = min(mask-{ctrl},key=lambda cpu:(layout[cpu]==layout[ctrl],cost(cpu)))
    services = mask - {desktop, ctrl}
    busy = {layout[desktop],layout[ctrl]}
    model = max(services,key=lambda v:(layout[v] not in busy,layout[v]!=layout[ctrl],-v))
    vision = max(services-{model},key=lambda v:(layout[v] not in busy|{layout[model]},
                                              layout[v]!=layout[model],layout[v]==layout[ctrl],v))
    return services, ({desktop}, {ctrl}, {model}, {vision})


def placement_controls():
    for mask in ({0,1,2,3}, {2,6,8,10}, {0,1,3,5,7,9,11,13}):
        shared, lanes = placement(mask)
        assert all(len(v)==1 for v in lanes) and len(set.union(*lanes))==4
        assert not shared & (lanes[0]|lanes[1]) and lanes[2]|lanes[3] <= shared
        assert shared | set.union(*lanes) == mask and lanes[1]=={max(mask)}
    for mask in ([],[2],[0,1,2],[0,1,1,2],[0,1,2,-1],[0,1,2,None]):
        try:
            placement(mask)
        except RuntimeError:
            continue
        raise AssertionError("invalid CPU selection accepted")
    for ids in ((0,1,0,1), (0,0,1,1), (2,3,3,2), (0,1,2,3), (0,1,2,3,0,1,2,3)):
        mask = set(range(len(ids)))
        shared, lanes = placement(mask, {n:(0,v) for n,v in enumerate(ids)})
        assert len(set.union(*lanes))==4 and shared.isdisjoint(lanes[0]|lanes[1])
        a,b,c,d=[ids[next(iter(lane))] for lane in lanes]
        assert a!=b and c!=d
        if len(set(ids))==2:
            assert b==d and a==c
        else:
            assert len({a,b,c,d})==4
    try:
        placement({0,1,2,3},{0:(0,1)})
    except RuntimeError:
        pass
    else:
        raise AssertionError("incomplete topology")
    print("LAYOUT_CONTROLS passed=5 refused=1", flush=True)
    print("ISOLATION_CONTROLS verified=3 refused=6", flush=True)


@contextlib.contextmanager
def workers():
    before = os.sched_getaffinity(0)
    layout = core_layout(before)
    shared, lanes = placement(before, layout, lane_survey(before), True)
    need(0 not in lanes[1], "boot CPU isolation")
    print("CONTROL_AFFINITY avoid_cpu0=true checked_layouts=96", flush=True)
    pressure = job_pressure()
    try:
        os.sched_setaffinity(0, shared)
        need(os.sched_getaffinity(0)==shared, "harness placement")
        yield shared, lanes
    finally:
        os.sched_setaffinity(0, before)
        need(os.sched_getaffinity(0)==before, "harness placement restore")
        print("ISOLATION_RESTORED",sorted(before),flush=True)
        after = job_pressure()
        if pressure is not None and after is not None:
            print("JOB_PRESSURE periods_throttled_usec", [b-a for a,b in zip(pressure,after)],flush=True)


def shorter_slice(attr):
    size, policy, flags, nice, priority, runtime, deadline, period, umin, umax = attr
    need(size == 56 and policy == os.SCHED_OTHER and flags == 0 and priority == 0
         and -20 <= nice <= 19 and not deadline and not period and 0 <= umin <= umax <= 1024,
         "normal unchanged scheduling attributes required")
    need(runtime > 0, "runner does not expose a fair scheduling slice")
    return (*attr[:5], min(runtime, 250_000), *attr[6:])


def slice_controls():
    good = (56, os.SCHED_OTHER, 0, 0, 0, 2800000, 0, 0, 0, 1024)
    cases = 0
    for duration in (100000,250000,700000,2800000):
        for nice in (-20,0,10,19):
            test = (*good[:3],nice,0,duration,*good[6:])
            want = shorter_slice(test)
            assert want[5] == min(250000,duration)
            assert test[:5]+test[6:] == want[:5]+want[6:]
            cases += 1
    for i, value in enumerate((48,1,1,20,1,0,100,100,1025,1025)):
        bad = list(good)
        bad[i] = value
        try:
            shorter_slice(tuple(bad))
        except RuntimeError:
            continue
        raise AssertionError("invalid scheduling input")
    assert cases == 16
    print("SLICE_CONTROLS verified=16 refused=10", flush=True)


class Placement:
    def __init__(self, child, masks):
        self.child = child
        self.shared, self.lanes = masks
        self.tasks = {}
        self.base = Path("/proc",str(child.pid),"task")

    def owned(self, tid):
        p = self.base / str(tid)
        need(self.child.poll() is None and type(tid) is int and tid>0
             and tid != self.child.pid and os.getuid()!=0, "vCPU task")
        key = p.stat()
        values = dict(s.split(":",1) for s in (p/"status").read_text().splitlines()
                      if s.startswith(("Tgid:", "Pid:", "Uid:")))
        need(int(values["Tgid"])==self.child.pid and int(values["Pid"])==tid
             and int(values["Uid"].split()[0])==os.getuid()
             and self.child.poll() is None and os.path.samestat(key,p.stat()), "task owner")
        return key

    def owned_leader(self):
        tid = self.child.pid
        need(self.child.poll() is None and tid > 0 and tid not in self.tasks
             and os.getuid()!=0, "live emulator leader")
        p = self.base / str(tid)
        key = p.stat()
        values = dict(s.split(":",1) for s in (p/"status").read_text().splitlines()
                      if s.startswith(("Tgid:", "Pid:", "Uid:")))
        need(int(values["Tgid"])==tid==int(values["Pid"])
             and list(map(int,values["Uid"].split())) == [os.getuid()]*4
             and os.path.samestat(key,p.stat()) and self.child.poll() is None,
             "emulator leader identity")
        return key

    def fair(self, start, leader=False):
        # Linux x86-64 native ABI. Never change the policy, weight, clamps
        # or priority. A failed call terminates this run with no retry.
        import ctypes as ct
        need(sys.platform=="linux" and os.uname().machine=="x86_64" and
             struct.calcsize("P")==8 and ct.sizeof(ct.c_long)==8, "scheduler ABI")
        if leader:
            tid = self.child.pid
            anchor, mask = self.leader_key, self.shared
            prefix = "IO_"
        else:
            [tid] = [key for key,(n,_) in self.tasks.items() if n==1]
            anchor, mask = self.tasks[tid][1], self.lanes[1]
            prefix = ""
        def identity():
            key = self.owned_leader() if leader else self.owned(tid)
            need(os.path.samestat(anchor,key) and os.sched_getaffinity(tid)==mask,
                 "owned scheduler subject")
        native = ct.CDLL(None, use_errno=True).syscall
        native.restype = ct.c_long
        record = struct.Struct("=IIQiIQQQII")
        def get():
            identity()
            raw = ct.create_string_buffer(record.size)
            need(native(315, tid, ct.byref(raw), record.size, 0)==0, "sched_getattr")
            identity()
            return record.unpack(raw.raw)
        if start:
            current = get()
            print(prefix+"SLICE_OBSERVED", os.uname().release.split("-")[0], *current, flush=True)
            self.scheduling[tid] = shorter_slice(current)
            if current != self.scheduling[tid]:
                raw = ct.create_string_buffer(record.pack(*self.scheduling[tid]), record.size)
                identity()
                need(native(314, tid, ct.byref(raw), 0)==0, "normal scheduling slice refused")
        actual = get()
        need(actual == self.scheduling[tid], "changed scheduling attributes")
        print(prefix+"SLICE_CHECK", "begin" if start else "end", *actual, flush=True)

    def set(self, cpus):
        ids = {v["cpu-index"]:v["thread-id"] for v in cpus}
        need(sorted(ids)==[0,1,2,3] and len(set(ids.values()))==4, "worker identity")
        for n in range(4):
            tid = ids[n]
            key = self.owned(tid)
            need(os.sched_getaffinity(tid)==self.shared, "inherited worker mask")
            self.tasks[tid] = n,key
        for tid, (n,key) in self.tasks.items():
            need(os.path.samestat(key,self.owned(tid)), "changed vCPU")
            os.sched_setaffinity(tid,self.lanes[n])
            need(os.path.samestat(key,self.owned(tid)), "vCPU disappeared")
        self.leader_key = self.owned_leader()
        self.scheduling = {}
        self.fair(True)
        self.fair(True, leader=True)
        self.before = self.snapshot()
        print("CPU_MAP guest", [sorted(x) for x in self.lanes],
              "shared",sorted(self.shared),flush=True)

    def snapshot(self):
        need(self.child.poll() is None and os.sched_getaffinity(0)==self.shared,
             "private processors")
        stats = {}
        for name in os.listdir(self.base):
            tid = int(name)
            try:
                actual = os.sched_getaffinity(tid)
            except ProcessLookupError:
                need(tid not in self.tasks,"lost worker")
                continue
            if tid not in self.tasks:
                if not actual or not actual <= self.shared:
                    # The task path comes only from the owned live child's task list.
                    # Preserve the original refusal. No helper is moved or signalled.
                    print("AUX_MASK_FAILURE", "member", (self.base/name).is_dir(),
                          "main", tid == self.child.pid, "seen", sorted(actual),
                          "allowed", sorted(self.shared), flush=True)
                need(actual and actual <= self.shared, "unexpected QEMU placement")
                continue
            n,key = self.tasks[tid]
            need(os.path.samestat(key, self.owned(tid)) and actual==self.lanes[n],
                 "worker placement changed")
            info = (self.base/name/"schedstat").read_text()
            stats[n] = list(map(int, info.split()))
            need(len(stats[n])==3, "worker run counters")
        need(sorted(stats)==[0,1,2,3], "worker census")
        return stats

    def report(self):
        after = self.snapshot()
        self.fair(False)
        self.fair(False, leader=True)
        for n in range(4):
            delta = [b-a for a,b in zip(self.before[n], after[n])]
            need(delta[0]>0 and min(delta)>=0, "per-worker clock")
            print("CPU_STATS vcpu",n,"run_ns",delta[0],"ready_ns",delta[1],
                  "turns",delta[2],flush=True)


class Monitor:
    def __init__(self, proc, channel):
        self.channel = channel
        self.proc = proc
        self.pending = b""
        self.seq = 0
        self.started = time.monotonic()
        self.until = self.started + 200

    def read(self, limit):
        while b"\n" not in self.pending:
            wait = limit - time.monotonic()
            need(wait > 0 and select.select([self.channel], [], [], wait)[0], "QMP timeout")
            data = self.channel.recv(32768)
            need(data and len(self.pending) < 1 << 19, "QMP ended")
            self.pending += data
        row, self.pending = self.pending.split(b"\n", 1)
        return json.loads(row)

    def command(self, name, *, screen=None, **params):
        self.seq += 1
        req = dict(execute=name, id=self.seq)
        if params:
            req["arguments"] = params
        payload = json.dumps(req).encode() + b"\n"
        if screen is None:
            self.channel.sendall(payload)
        else:
            need(name == "getfd" and params == {"fdname": "screen"}
                 and screen.family == socket.AF_UNIX and screen.getpeername() == "",
                 "only an anonymous scanout peer may be passed")
            control = [(socket.SOL_SOCKET, socket.SCM_RIGHTS, struct.pack("i",screen.fileno()))]
            need(self.channel.sendmsg([payload],control)==len(payload), "display peer transfer")
        limit = min(self.until, time.monotonic() + 6)
        while True:
            rec = self.read(limit)
            if "event" in rec:
                need(rec["event"] not in {"GUEST_PANICKED", "BLOCK_IO_ERROR", "WATCHDOG"}, "bad event")
                continue
            if "error" in rec:
                print("MONITOR_ERROR", name, re.sub("[^a-zA-Z0-9 _./-]", " ", str(rec["error"])[:160]), flush=True)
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
        self.cpu_policy.set(cpus)
        self.dispatch.begin(cpus)
        with self.display_peer as peer:
            self.command("getfd", screen=peer, fdname="screen")
            self.command("add_client", protocol="@dbus-display", fdname="screen")
        self.display.start()
        self.command("cont")
        need(self.command("query-status")["running"], "resume state")


def faults(raw):
    base = raw.lower()
    for msg in FAILED:
        need(msg.lower() not in base, "guest failure " + msg.decode())


def retire(run):
    raw = (run / "serial.log").read_bytes()
    faults(raw)
    expected = (b"[NV] default=NVDriver v0.4.0 commit=84225abe7d4097cf51fb43c7fbe33441f9d38603 "
                b"preferred=621.73.03 displays=0 candidates=0 inventory=empty fallback=framebuffer+cpu")
    need(raw.count(expected) == 1, "NVDriver software boot identity")
    print("NV_BOOT", expected.decode())
    cpus = re.findall(rb"\[SMP\]\s+cpu(\d+): apic_id=(\d+) state=(?:online|parked) init_count=1 ", raw)
    need(sorted(cpus) == [(b"0", b"0"), (b"1", b"1"), (b"2", b"2"), (b"3", b"3")], "smp inventory")
    for phrase in (b"[TEST:PASS] smp cpus=4 verdict=1", b"[VISION] ready mask=8 image_pages=4",
                   b"[VISION] rgb-v1 selected", b"[ONBOARD] running screen=0 ctrl_mask=2 model_mask=4 reserved=2",
                   b"[SCANOUT] page-v1 attached 1280x800x32 hidden=3", b"[SCANOUT] flip=1 page=1",
                   b"[DESKTOP] boot screen=1280x800", b"[ONBOARD] invalid=0 double=0 concurrent=0 ",
                   *[b"[CPU] CPU%d scheduling (Gate 5A)" % n for n in (1, 2, 3)], CLOSED):
        need(phrase in raw, "guest marker " + phrase.decode())
    resumed = re.findall(rb"\[ONBOARD\] idle resumed2=([1-9]\d*) resumed3=([1-9]\d*) restored=true ipi2=true ipi3=true", raw)
    need(len(resumed) == 1 and raw.count(b"[ONBOARD] idle ") == 1 and
         b"[ONBOARD] worker " not in raw, "worker resumes and AP wake")
    print("WORKER_IDLE model", int(resumed[0][0]), "vision", int(resumed[0][1]), "restored", 1)
    counts = re.findall(rb"\[ONBOARD\] sched hz=(\d+) samples=(\d+) slow=(\d+)", raw)
    events = re.findall(rb"\[ONBOARD\] wait start=(\d+) span=(\d+) owner=(\d+)", raw)
    need(len(counts) == raw.count(b"[ONBOARD] sched ") == 1, "scheduler counters")
    hz, samples, slow = map(int, counts[0])
    need(hz >= 1000 and samples > 0 and slow <= samples and
         len(events) == raw.count(b"[ONBOARD] wait ") == min(16, slow) and
         all(int(start) > 0 and int(span) >= hz // 1000 and int(owner) in (0, 1, 2, 3, 65535)
             for start, span, owner in events), "scheduler accounting")
    print("SCHED_SAMPLE", hz, samples, slow, len(events))
    startup = re.findall(rb"\[ONBOARD\] startup resumed2=([1-9]\d*) resumed3=([1-9]\d*)", raw)
    loaded = re.findall(rb"\[ONBOARD\] loaded_ms=\[Some\((\d+)\), Some\((\d+)\), Some\((\d+)\)\]", raw)
    need(len(startup) == raw.count(b"[ONBOARD] startup ") == 1 and
         len(loaded) == raw.count(b"[ONBOARD] loaded_ms=") == 1, "startup missing")
    ctrl, model, vision = map(int, loaded[0])
    need(0 <= ctrl <= model <= vision < 3000 and b"[ONBOARD] readiness timeout" not in raw,
         "startup deadline")
    print("STARTUP_IDLE", int(startup[0][0]), int(startup[0][1]), ctrl, model, vision)
    switches = re.findall(rb"\[ONBOARD\] deferred kept=(\d+) switched=(\d+)", raw)
    ranked = re.findall(rb"\[ONBOARD\] peak=(\[[0-9, ]+\])", raw)
    totals = re.findall(rb"\[ONBOARD\] release=(\[[0-9, ]+\])", raw)
    epochs = re.findall(rb"\[ONBOARD\] armed=(\d+) ", raw)
    need(len(switches) == len(ranked) == len(totals) == len(epochs) == 1, "dispatch trace")
    kept, switched = map(int, switches[0])
    peak = json.loads(ranked[0])
    counts = json.loads(totals[0])
    arm = int(epochs[0])
    need(kept > 0 and len(peak)==7 and len(counts)==15, "bounded early return exercised")
    tick, due, published, prior, resume, polled, stamp = peak
    need(tick > 0 and due >= arm and (due-arm)%4_000_000 == 0 and
         published <= polled and (not prior or published <= prior < due) and
         (not resume or published <= resume <= polled) and due <= polled <= stamp and
         stamp-due == counts[12] and due-arm == counts[13], "peak capture chronology")
    print("CONTROL_RETURN", kept, switched, "peak", tick, "poll_ns", polled-due,
          "snapshot_ns", stamp-polled)
    tails = re.findall(rb"\[ONBOARD\] tail turns=(\d+) blocks=(\d+) completions=(\d+) busy=(\d+)", raw)
    spans = re.findall(rb"\[ONBOARD\] inferred=\d+ accepted=\d+ fast_max=\d+ decision_max=\d+ painted=(\d+) delivered=(\d+)", raw)
    need(len(tails) == len(spans) == 1, "transfer coverage")
    turns, blocks, done, busy = map(int, tails[0])
    paints, packets = map(int, spans[0])
    need(0 < turns <= paints and 0 < blocks <= 4*turns and
         0 <= done <= min(packets, blocks, turns) and 0 <= busy <= turns-done and
         4*(turns-done-busy)+done <= blocks <= 4*turns-busy, "bounded transfer coverage")
    print("WIRE_TAIL", turns, blocks, done, busy)
    batch_counts=re.findall(rb"\[ONBOARD\] model_wait combined=(\d+) ticks=(\d+) late=(\d+) max_ns=(\d+)",raw)
    worker_counts=re.findall(rb"\[ONBOARD\] published=(\d+) poll_parks=(\d+) poll_groups=(\d+) poll_late=(\d+) errors=(\d+) slowest=(\d+) source=(\d+)",raw)
    need(len(batch_counts)==len(worker_counts)==1, "model wait reporting")
    combined, ticks, delayed, max_ns=map(int,batch_counts[0])
    pubs, parks, groups, late_polls, errs, slow, last_source=map(int,worker_counts[0])
    need(0<combined<=min(parks,last_source) and 2*combined<=ticks<=6*combined
         and 0<=delayed<=min(combined,late_polls) and late_polls<=parks
         and max_ns>0 and groups>0 and 0<pubs<=last_source and not errs and slow>0,
         "bounded empty model waits")
    print("MODEL_WAIT",combined,ticks,delayed,max_ns,"issued",pubs,"source",last_source)
    poll_rows = re.findall(rb"\[ONBOARD\] poll_budget=(\[[0-9, ]+\])", raw)
    freq_rows = re.findall(rb"\[ONBOARD\] sched hz=(\d+) samples=", raw)
    ctrl_rows = re.findall(rb"\[ONBOARD\] ticks=(\d+) start=", raw)
    need(len(poll_rows) == len(freq_rows) == len(ctrl_rows) == 1, "poll counters")
    snapshot, rate, canonical, budgeted, groups_saved, limits = json.loads(poll_rows[0])
    ref_hz, commands = int(freq_rows[0]), int(ctrl_rows[0])
    need(0 < snapshot <= commands and canonical >= snapshot + budgeted
         and 100_000_000 <= rate <= 10_000_000_000 and 100 * abs(rate - ref_hz) <= ref_hz
         and budgeted > 0 and 0 < groups_saved <= 127 * budgeted
         and limits * 127 <= groups_saved, "nonempty bounded rechecks")
    print("POLL_BUDGET", snapshot, rate, canonical, budgeted, groups_saved, limits)
    need(all(counts[k] == 0 for k in (0,1,2,4,11,14)) and resume == 0,
         "reserved controller entered a timer wait")
    print("CONTROL_RESIDENT", commands, "timer_waits", counts[0], "parked_releases", counts[14])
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
            vm.display.drain(chat)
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
                vm.display.request(target, seq, p)
                shots += 1
                while target <= seq:
                    target = next(targets, 1 << 40)
            if seq >= 2118 and not observer_tap.delay_tail.is_set():
                # Roughly 100 control periods before the unchanged stop.
                need(shots == 171, "last screen capture not complete")
                need(vm.display.captured == shots, "display still pending")
                observer_tap.delay_tail.set()
            if seq >= 2130 and ending is None:
                observer_tap.retire()
                ending = time.monotonic() + 9
                print("STOP once=1 frame", seq, "captures", shots, flush=True)
            time.sleep(0.027 if not seq or target-seq > 3 else 0.012)


def operate(run, media, verify, built, masks):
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
        core.census("screen-worker", run, 3072)
        verify()
        channel, control = socket.socketpair(socket.AF_UNIX)
        stack.enter_context(channel)
        stack.enter_context(control)
        channel.settimeout(6)
        pixels, peer = socket.socketpair(socket.AF_UNIX)
        stack.enter_context(pixels)
        stack.enter_context(peer)
        reader = stack.enter_context(display.reader(run, env, pixels))
        core.census("launch", run, 3072)
        verify()
        inherited = tuple(f for f, _, _ in media.fds) + (control.fileno(),)
        need(min(inherited)>2 and len(inherited)==len(set(inherited)), "monitor descriptor")
        launch = options(media, control.fileno())
        core.put(run / "started", b"one\n")
        child = sp.Popen(launch, cwd=run, env=env, pass_fds=inherited,
                         close_fds=True, start_new_session=True, stdin=sp.DEVNULL, stdout=sp.DEVNULL, stderr=err,
                         bufsize=0)
        vm = Monitor(child, channel)
        quit_ack = False
        handle = None
        try:
            handle = os.pidfd_open(child.pid)
            stack.callback(os.close, handle)
            need(os.path.samefile("/proc/%d/exe" % child.pid, core.EMULATOR), "owned process")
            control.close()
            vm.cpu_policy = Placement(child, masks)
            vm.display_peer = peer
            vm.display = reader
            try:
                with observer.DispatchTrace(child) as trace:
                    vm.dispatch = observer_tap.dispatch = trace
                    exercise(run, vm, observer_tap, verify, chat)
                    vm.display.finish()
            finally:
                if hasattr(vm.cpu_policy, "before") and child.poll() is None:
                    vm.cpu_policy.report()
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
            channel.close()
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
        reader.save()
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
    display.controls()
    observer.grid_controls()
    placement_controls()
    survey_controls()
    slice_controls()
    with workers() as masks:
        audit_data, answers = operate(run, media, verify, built, masks)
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
