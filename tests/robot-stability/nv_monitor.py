"""Run the public AIOS lab image under unprivileged TCG, with no network."""
import base64
import binascii
import contextlib
import hashlib
import json
import math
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
import nv_capture as display

need = core.need
PINS = {
    "qemu-system-x86_64": "774bfda7b6e41beece5b3abff3568b08b268e0df126eb3b301c1d533a25f2510",
    "OVMF_CODE_4M.fd": "ad23261d43116abc3747d59a7837fbf578c9586a8993f4eeba064cd07eccb083",
    "OVMF_VARS_4M.fd": "5d2ac383371b408398accee7ec27c8c09ea5b74a0de0ceea6513388b15be5d1e",
    "vision_model.bin": "bb99415fb608103f26834c74dd506599360e7a2540cd64843f762077a14da92a",
    "vision_views.bin": "36821baa22d6703dcd767115db2fb49227bd3ae4fca9a3009b9abb8bce728159",
    "aios-kernel.efi": "69e8ec9f3066b1fce66aef7f7e4e291f54a57c633f1c1fec9b51482384eebe85",
    "from-fat.efi": "69e8ec9f3066b1fce66aef7f7e4e291f54a57c633f1c1fec9b51482384eebe85",
    "base.img": "53cc762da4f8c5f6fc0bb50ea7c2311306582efa3f9464db641177c2ae6a95ed"
}
SOURCE = {
    "nv_capture.py": "22c62c63ecd99fff553853d46f6d5894314d48d3600f022844fec13eaf6e85c6",
    "display.py": "3bf7801e9b418b20b2217ce4e01b426dbf77b2691eb9305697b127a60d73d12e",
    "probe.py": "03bad089f00240fcd13c6fda6afe2c000899ac487159a648ee50734efd8b4a4e",
    "attention.rs": "1ee378e9373c9d819ee0c0460895501a6571246075a722279ee7b7136d3ba4c9",
    "disk.py": "0e3dc2ce74836a3f32ab065a4e3b4e2cfa637c007d66bf1a784050b2b9d9a51f",
    "recovery.py": "171f04d7f67a24a2b497b29561741de4a4ad57282a2a15735de96307716c1124",
    "observer.py": "4e40d08ddad9d812c3b78d9589c929490c6ac7e587eacd2b9314cb449b576af4",
    "runner.py": "4c976e65bf066ff54be013b569d5eebd432f76f419a8b34bc11e2e4d386ddccd",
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
DISPLAY_EVIDENCE = []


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
            "-object", "main-loop,id=aiosloop,thread-pool-min=4",
            "-S", "-m", "1024", "-mem-prealloc", "-smp", "4", "-display", "dbus,p2p=on,gl=off", "-vga", "std",
            "-monitor", "none",
            "-chardev", f"socket,id=control,fd={monitor},server=off",
            "-mon", "chardev=control,mode=control", "-serial", "file:serial.log",
            "-rtc", "base=utc,clock=host", "-no-reboot", "-no-shutdown", "-nic", "none",
            "-fw_cfg", "name=opt/aios.boot,string=desktop",
            "-fw_cfg", "name=opt/aios.assistant,string=local-v1",
            "-fw_cfg", "name=opt/aios.servo,string=khz-v1",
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


def dispatch_scores(mask,layout,prior,probes):
    # The boot core remains the service core. Its score is deliberately
    # unchanged relative to its sibling. Only the choice between the two
    # eligible control CPUs uses the extra, actively scheduled probes.
    need(len(mask)==4 and 0 in mask and set(layout)==set(prior)==mask
         and len(set(layout.values()))==2,"expected survey geometry")
    eligible={cpu for cpu in mask if layout[cpu]!=layout[0]}
    need(len(eligible)==2 and set(probes)==eligible,"incomplete candidate probes")
    result={n:(0,0,0,prior[n]) for n in mask}
    for cpu,blocks in probes.items():
        need(len(blocks)==4 and all(len(row)==5 and all(type(x) is int and x>=0 for x in row)
             for row in blocks),"probe layout")
        for count,worst,severe,tail,span in blocks:
            need(count>0 and severe<=count and 0<worst<=span and tail<=span
                 and span>=250_000_000 and (worst>=250_000)==(severe>0)
                 and (worst>=50_000)==(tail>0) and (not tail or worst<=tail),
                 "inconsistent probe")
        result[cpu]=(max(v[1] for v in blocks),sum(v[2] for v in blocks),
                     sum(v[3] for v in blocks),prior[cpu])
    return result


def service_probe(mask,layout,prior):
    need(os.sched_getaffinity(0)==mask and len(mask)==4 and 0 in mask and set(layout)==mask,
         "probe ownership")
    pair=sorted(c for c in mask if layout[c]!=layout[0])
    need(len(pair)==2 and layout[pair[0]]==layout[pair[1]], "probe pair")
    reports={n:[] for n in pair}
    stamp=time.monotonic_ns
    try:
        for n in (*pair,*reversed(pair),*reversed(pair),*pair):
            os.sched_setaffinity(0,{n})
            need(os.sched_getaffinity(0)=={n},"observer placement")
            prev=start=stamp()
            count=worst=severe=tail=0
            while prev-start<250_000_000:
                now=stamp()
                gap=now-prev
                if gap>worst:
                    worst=gap
                if gap>=50_000:
                    tail+=gap
                    severe+=int(gap>=250_000)
                count+=1
                prev=now
            need(os.sched_getaffinity(0)=={n},"observer moved")
            reports[n].append((count,worst,severe,tail,prev-start))
    finally:
        os.sched_setaffinity(0,mask)
        need(os.sched_getaffinity(0)==mask,"observer restore")
    scores=dispatch_scores(mask,layout,prior,reports)
    for cpu in pair:
        print("DISPATCH_SURVEY",cpu,*scores[cpu][:3],json.dumps(reports[cpu],separators=(",",":")),flush=True)
    print("DISPATCH_RESTORED",sorted(mask),flush=True)
    return scores


def dispatch_controls():
    tests=0
    for cores in ((0,0,1,1),(0,1,1,0),(0,1,0,1)):
        layout=dict(enumerate(cores))
        mask=set(layout)
        a,b=[v for v in mask if layout[v]]
        c,d=[v for v in mask if not layout[v]]
        prior={v:(v,2,3) for v in mask}
        fast=(1000,5_000,0,0,250_000_000)
        for x,y in [(fast,(500,60000,0,60000,250_000_000)),
                    ((600,250000,1,250000,250_000_000),(700,250000,2,500000,250_000_000)),
                    ((800,60000,0,60000,250_000_000),(900,60000,0,116000,250_000_000))]:
            for good,bad in ((a,b),(b,a)):
                v=dispatch_scores(mask,layout,prior,{good:[x]*4,bad:[y]*4})
                shared,lanes=balanced_services(mask,layout,v)
                need(lanes[1]=={good} and shared=={c,d} and lanes[0]=={c},"probe ranking")
                tests+=1
        v=dispatch_scores(mask,layout,prior,{a:[fast]*4,b:[fast]*4})
        need(balanced_services(mask,layout,v)[1][1]=={min(a,b)},"original tie break")
        tests+=1
    refused=0
    for p in [{}, {a:[fast]*4},{a:[fast]*3,b:[fast]*4},{c:[fast]*4,b:[fast]*4},
              {a:[(0,1000,0,0,250000000)]*4,b:[fast]*4},
              {a:[(2,50000,0,0,250000000)]*4,b:[fast]*4},
              {a:[(5,250000,0,250000,250000000)]*4,b:[fast]*4},
              {a:[(1,5,0,0,1)]*4,b:[fast]*4}]:
        try: dispatch_scores(mask,layout,prior,p)
        except RuntimeError: refused+=1
        else: raise AssertionError("invalid probe admitted")
    need((tests,refused)==(21,8),"probe controls")
    print("DISPATCH_CONTROLS good=21 refused=8",flush=True)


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


def long_survey(mask, layout, scores, windows, *, sample_ns=12_000_000_000):
    need(type(sample_ns) is int and sample_ns in (12_000_000_000,2_000_000_000),
         "survey profile")
    # Resolve close, sub-quarter-slot probes using the existing six
    # background samples. These observations cannot delay or veto a boot.
    need(len(mask)==4 and 0 in mask and mask==set(layout)==set(scores)
         and len(set(layout.values()))==2 and len(windows)==6,"survey extent")
    pair=sorted(n for n in mask if layout[n]!=layout[0])
    need(len(pair)==2,"eligible pair")
    a,b=pair
    need(all(len(scores[n])==4 and type(scores[n][0]) is int and scores[n][0]>0
             for n in (a,b)), "active score")
    elapsed=0
    busy={a:0,b:0}
    for span,rows in windows:
        need(type(span) is int and span>=sample_ns and len(rows)==4 and
             all(len(row)==4 and all(type(x) is int and x>=0 for x in row)
                 for row in rows) and [row[0] for row in rows]==sorted(mask),
             "background sample")
        elapsed+=span
        for n,runtime,_,_ in rows:
            if n in busy: busy[n]+=runtime
    original=min((a,b),key=lambda n:(scores[n],-n))
    override=(max(scores[a][0],scores[b][0])<250_000 and
              1000*abs(busy[a]-busy[b])>elapsed)
    winner=min(busy,key=busy.get) if override else original
    order={n:(int(n in busy and n!=winner),scores[n]) for n in mask}
    return order,(a,b,busy[a],busy[b],elapsed,original,winner,int(override))


def long_controls():
    valid=denied=0
    mask=set(range(4))
    for peer in (1,2,3):
        layout={n:int(n not in (0,peer)) for n in mask}
        a,b=sorted(mask-{0,peer})
        for delta in (-72_000_001,-72_000_000,0,72_000_000,72_000_001):
            for gap in (249999,250000,250001):
                for top in (a,b):
                    for extra in (0,1000):
                        scores={n:(gap-1 if n==top else gap,0,0,(0,0,0)) for n in mask}
                        windows=[(12_000_000_000,[[n,0,0,0] for n in range(4)]) for _ in range(6)]
                        windows[-1][1][a][1]=max(0,delta)
                        windows[0][1][b][1]=max(0,-delta)
                        windows[-1]=(12_000_000_000+extra,windows[-1][1])
                        order,info=long_survey(mask,layout,scores,windows)
                        override=(gap==249999 and abs(delta)==72_000_001 and extra==0)
                        expected=(b if delta>0 else a) if override else top
                        service,lanes=balanced_services(mask,layout,order)
                        need(lanes[1]=={expected} and lanes[3]=={a,b}-{expected}
                             and service=={0,peer} and info[5:]==(top,expected,int(override))
                             and info[:5]==(a,b,max(0,delta),max(0,-delta),72_000_000_000+extra),
                             "long survey boundary")
                        valid+=1
        scores[a]=scores[b]
        tied=[(12_000_000_000,[[n,1,1,1] for n in range(4)]) for _ in range(6)]
        need(long_survey(mask,layout,scores,tied)[1][5:]==(b,b,0),"survey tie")
        valid+=1
        rows=tied[0][1]
        for malformed in [tied[1:],tied+tied[:1],[(1,rows)]*6,[(True,rows)]*6]+[
             [(12_000_000_000,bad)]*6 for bad in (rows[1:],rows[::-1],rows[:3]+rows[1:2],
             rows[:3]+[[3,1,-1,1]],rows[:3]+[[3,True,1,1]],rows[:3]+[[3,1,0]])]:
            try: long_survey(mask,layout,scores,malformed)
            except RuntimeError:denied+=1
            else:raise AssertionError("invalid survey accepted")
    need((valid,denied)==(183,30),"survey control count")
    print("PREFLIGHT_CONTROLS valid=183 denied=30",flush=True)


def quick_controls():
    period=2_000_000_000
    mask=set(range(4))
    layout={0:0,1:0,2:1,3:1}
    scores={n:(100+n,0,0,0) for n in mask}
    valid=denied=0
    for extra in (-1,0,1):
        cases=[(period,[[n,0,0,0] for n in range(4)]) for _ in range(6)]
        cases[-1][1][2][1]=12_000_000+extra
        order,info=long_survey(mask,layout,scores,cases,sample_ns=period)
        expected=3 if extra>0 else 2
        need(info[4:]==(6*period,2,expected,int(extra>0)) and
             balanced_services(mask,layout,order)[1][1]=={expected},"quick boundary")
        valid+=1
    short=cases[:-1]+[(period-1,cases[-1][1])]
    for series,step in ((short,period),(cases[:-1],period),(cases,0),(cases,True),
                        (cases,period-1),(cases,12_000_000_000)):
        try: long_survey(mask,layout,scores,series,sample_ns=step)
        except RuntimeError: denied+=1
        else: raise AssertionError("invalid quick survey accepted")
    need((valid,denied)==(3,6),"quick control count")
    print("QUICK_CONTROLS valid=3 denied=6",flush=True)


def servo_placement(allowed, layout, scores):
    # Do not put I/O, the observer or the AI worker beside the servo on a
    # dual-core SMT runner. The camera spends most of the time asleep.
    mask = set(allowed)
    need(set(layout)==set(scores)==mask and len(set(layout.values()))>=2,
         "two physical cores and a complete survey required")
    boot = layout.get(0)
    ranked = {n:(layout[n]==boot,scores[n]) for n in mask}
    shared, lanes = placement(mask, layout, ranked, True)
    ctrl, = lanes[1]
    io = {cpu for cpu in shared if layout[cpu] != layout[ctrl]}
    need(io and layout[ctrl] != boot and io.isdisjoint(lanes[0]|lanes[1])
         and len(set.union(*lanes)) == 4, "controller core protection")
    return io,lanes


def balanced_services(allowed, layout, scores):
    # Never move a vCPU. Let the Linux scheduler choose the less loaded
    # service sibling for emulator I/O and the display observer. No task
    # outside this owned emulator and harness is pinned or reprioritized.
    io, lanes = servo_placement(allowed, layout, scores)
    controller, = lanes[1]
    mask = {cpu for cpu in allowed if layout[cpu] != layout[controller]}
    need(io <= mask and lanes[0] <= mask and lanes[2] <= mask
         and mask.isdisjoint(lanes[1]) and len(mask) >= 2, "service core placement")
    return mask, lanes


def control_pair(allowed, layout, services, lanes):
    # On a dual-core SMT runner the camera and controller already own the
    # two logical CPUs of one physical core. Let Linux run the controller
    # on the other sibling as well. No other masks or guest CPUs move.
    mask=set(allowed)
    need(set(layout)==mask and len(lanes)==4 and all(len(s)==1 and s<=mask for s in lanes)
         and len(set.union(*lanes))==4, "four distinct original masks")
    desktop,ctrl,model,vision=lanes
    home,=ctrl
    siblings={n for n in mask if layout[n]==layout[home]}
    need(0 not in siblings and services==mask-siblings and (desktop|model)<=services,
         "controller excluded from all services")
    if len(mask)!=4 or len(services)!=2 or len(siblings)!=2 or not vision<=siblings:
        return lanes
    return desktop,siblings,model,vision


def dedicated_control(allowed, layout, services, lanes):
    # A single home for the servo. Camera may share the same physical
    # core or a service CPU, but never the servo's logical thread.
    mask=set(allowed)
    need(len(mask)==4 and 0 in services and len(services)==2
         and set(layout)==mask and services<=mask and len(lanes)==4
         and all(len(v)==1 for v in lanes) and set.union(*lanes)==mask,
         "invalid processor survey")
    desktop,ctrl,model,camera=lanes
    other=mask-services
    need(desktop|model==services and ctrl|camera==other
         and len({layout[n] for n in mask})==2
         and len({layout[n] for n in services})==len({layout[n] for n in other})==1,
         "expected two complete SMT pairs")
    return desktop,ctrl,model,mask-ctrl


def dedicated_controls():
    import itertools
    passed=0
    for numbers in ((0,1,2,3),(0,7,11,18)):
        pool=set(numbers)
        for ids in ((0,1,0,1),(0,0,1,1),(0,1,1,0)):
            topology={n:(0,i) for n,i in zip(numbers,ids)}
            for order in itertools.permutations(numbers):
                scores={n:(i,1,0) for i,n in enumerate(order)}
                service,lanes=balanced_services(pool,topology,scores)
                original=[s.copy() for s in lanes]
                plan=dedicated_control(pool,topology,service,lanes)
                assert list(lanes)==original and list(plan[:3])==original[:3]
                assert plan[1]=={next(n for n in order if topology[n]!=topology[0])}
                assert plan[3]==pool-plan[1] and not plan[1]&(plan[0]|plan[2]|plan[3]|service)
                assert service=={n for n in pool if topology[n]==topology[0]}
                passed+=1
    base=({0},{2},{1},{3})
    bad=[((0,0,1,1),{0},base), ((0,0,1,1),{0,1},({0},{2},{1},{2})),
         ((0,0,1,1),{0,1},({0},{2,3},{1},{3})), ((0,0,1,1),{2,3},base),
         ((0,1,0,1),{0,1},base), ((0,0,1,2),{0,1},base),
         ((0,0,0,0),{0,1},base), ((0,0,1),{0,1},base),
         ((0,0,1,1),{0,1},({0},{2},{1},{4})), ((0,0,1,1),{0,1},base[:3])]
    for ids,servers,pins in bad:
        try:
            dedicated_control({0,1,2,3},dict(enumerate(ids)),servers,pins)
        except RuntimeError:
            continue
        raise AssertionError("invalid dedicated topology accepted")
    assert passed==144
    print("DEDICATED_CONTROL layouts=144 refused=10",flush=True)


def separate_camera(allowed, layout, services, lanes):
    # Require a complete two-core SMT layout and the original four
    # different pins. The controller keeps the same choice of siblings.
    # Run all other guest work on the service core, including vision.
    desktop,control,model,camera=control_pair(allowed,layout,services,lanes)
    need(len(allowed)==4 and 0 in services and len(services)==len(control)==2
         and desktop|model==services and camera<=control
         and control.isdisjoint(services) and services|control==set(allowed)
         and len({layout[c] for c in control})==len({layout[c] for c in services})==1,
         "dedicated servo requires two complete cores")
    return desktop,control,model,set(services)


def reserved_core(allowed,layout,services,lanes):
    # The controller gets a single logical CPU. No workload in this job
    # may move to the other sibling of its core, even during a photo.
    # This makes no claim about Linux background work or the hypervisor.
    desktop,ctrl,model,_=dedicated_control(allowed,layout,services,lanes)
    _,pair,_,camera=separate_camera(allowed,layout,services,lanes)
    need(len(ctrl)==1 and ctrl<pair and desktop|model==camera==services and
         not pair&services and 0 in services and len(allowed)==4,"reserved controller")
    return desktop,ctrl,model,camera


def distinct_lanes(mask,layout,services,lanes):
    # Preserve the surveyed controller and service pair. CPU3 (vision)
    # may share the physical controller core, never its logical CPU.
    desktop,ctrl,model,_=reserved_core(mask,layout,services,lanes)
    camera=set(mask)-services-ctrl
    need(lanes[3]==camera and len(camera)==len(ctrl)==1 and
         desktop|model==services and ctrl.isdisjoint(services|camera)
         and set.union(*lanes)==mask and all(len(s)==1 for s in lanes),
         "distinct virtual CPU targets")
    return desktop,ctrl,model,camera


def distinct_controls():
    import itertools
    good=bad=0
    for ids in ((0,1,0,1),(0,0,1,1),(0,1,1,0)):
        layout={i:(0,id_) for i,id_ in enumerate(ids)}
        for order in itertools.permutations(range(4)):
            rank={i:(j,1,1) for j,i in enumerate(order)}
            services,orig=balanced_services(set(layout),layout,rank)
            actual=distinct_lanes(set(layout),layout,services,orig)
            assert actual==tuple(orig) and len(set.union(*actual))==4
            assert actual[1]=={next(n for n in order if ids[n]!=ids[0])}
            assert actual[3]==set(range(4))-services-actual[1]
            good+=1
            for target in range(4):
                changed=list(actual)
                changed[target]=set(actual[(target+1)%4])
                try:
                    distinct_lanes(set(layout),layout,services,changed)
                except RuntimeError:
                    bad+=1
                else:
                    raise AssertionError("overlapping CPU targets")
    need(good==72 and bad==288,"four-lane placement")
    print("DISTINCT_CONTROLS valid=72 refused=288",flush=True)


def reserved_controls():
    import itertools
    passed=bad=0
    for ids in ((0,1,0,1),(0,0,1,1),(0,1,1,0)):
        layout={cpu:(0,core) for cpu,core in enumerate(ids)}
        for order in itertools.permutations(range(4)):
            scores={cpu:(j,1,1) for j,cpu in enumerate(order)}
            shared,base=balanced_services(set(layout),layout,scores)
            view=reserved_core(set(layout),layout,shared,base)
            choice=next(cpu for cpu in order if ids[cpu]!=ids[0])
            assert view[1]=={choice} and view[0]|view[2]==view[3]==shared
            assert all(ids[k]!=ids[choice] for k in shared) and base[:3]==view[:3]
            passed+=1
            try:
                reserved_core(set(layout),layout,shared,base[:3]+(base[1],))
            except RuntimeError:
                bad+=1
            else:
                raise AssertionError("accepted duplicate target")
    need(passed==bad==72,"reserved controls")
    print("RESERVED_CONTROLS valid=72 refused=72",flush=True)


def separate_camera_controls():
    import itertools
    cases=0
    for ids in ((0,1,0,1),(0,0,1,1),(0,1,1,0)):
        layout={cpu:(0,core) for cpu,core in enumerate(ids)}
        for order in itertools.permutations(range(4)):
            scores={cpu:(j,1,1) for j,cpu in enumerate(order)}
            shared,base=balanced_services(set(layout),layout,scores)
            plan=separate_camera(set(layout),layout,shared,base)
            assert plan[:3]==control_pair(set(layout),layout,shared,base)[:3]
            assert plan[3]=={c for c in range(4) if ids[c]==ids[0]}==shared
            assert not plan[1] & (plan[0]|plan[2]|plan[3]|shared)
            cases+=1
    rejects=0
    for cores,services,mask in [
            ((0,1,2,3),{0,1,3},({0},{2},{1},{3})),
            ((0,0,1,1),{0,1},({0},{2},{1},{2})),
            ((0,0,1,1),{0,1,2},({0},{2},{1},{3})),
            ((0,0,1,1),{2,3},({2},{1},{3},{0})),
            ((0,0,1,2),{0,1},({0},{2},{1},{3})),
            ((0,1,2,2),{0,1},({0},{2},{1},{3}))]:
        try:
            separate_camera({0,1,2,3},dict(enumerate(cores)),services,mask)
        except RuntimeError:
            rejects+=1
    need((cases,rejects)==(72,6),"camera separation controls")
    print("CONTROL_ONLY tested=72 refused=6",flush=True)


def pair_controls():
    import itertools
    n=0
    for cores in ((0,1,0,1),(0,0,1,1),(0,1,1,0),(0,1,2,3)):
        for perm in itertools.permutations(range(4)):
            topology={a:(0,k) for a,k in enumerate(cores)}
            scores={a:(j,1,1) for j,a in enumerate(perm)}
            shared,lanes=balanced_services(set(topology),topology,scores)
            revised=control_pair(set(topology),topology,shared,lanes)
            assert revised[0]==lanes[0] and revised[2:]==lanes[2:]
            assert revised[1]==(lanes[1] if len(set(cores))==4 else lanes[1]|lanes[3])
            assert revised[1].isdisjoint(shared|{0})
            n+=1
    sides={0:(0,0),1:(0,0),2:(0,1),3:(0,1)}
    for service,pins in [({0,1,2},({0},{2},{1},{3})),({0,1},({0},{2},{1},{2})),
                         ({0,1},({0},{2},{3},{1})),({2,3},({2},{1},{3},{0})),
                         ({0,1},({0},{2,3},{1},{3})),({0,1},({0},{2},{1},{4}))]:
        try:
            control_pair(set(sides),sides,service,pins)
        except RuntimeError:
            continue
        raise AssertionError("unsafe placement")
    assert n==96
    print("CONTROL_PAIR tested=96 rejected=6",flush=True)


def servo_placement_controls():
    import itertools
    count = 0
    for ids in ((0,1,0,1), (0,0,1,1), (2,3,3,2), (0,1,2,3)):
        layout = {n:(0,c) for n,c in enumerate(ids)}
        for order in itertools.permutations(range(4)):
            rank = {n:(r,3,1) for r,n in enumerate(order)}
            io, lanes = servo_placement(set(layout),layout,rank)
            d,c,m,v = [next(iter(l)) for l in lanes]
            assert set((d,c,m,v))==set(layout)
            assert c==next(n for n in order if ids[n]!=ids[0])
            assert io=={n for n in (m,v) if ids[n]!=ids[c]}
            services, fixed = balanced_services(set(layout),layout,rank)
            assert fixed == lanes and services == {n for n in layout if ids[n]!=ids[c]}
            assert ids[d]!=ids[c] and ids[m]!=ids[c] and m in io
            if len(set(ids))==2:
                assert ids[v]==ids[c] and ids[m]==ids[0] and io=={m}
            else:
                assert io=={m,v}
            count += 1
    nozero = {2,3,4,5}
    io,lanes = servo_placement(nozero,{n:(0,n//2) for n in nozero},{n:(0,0,0) for n in nozero})
    assert lanes[1]=={5} and io=={2}
    for ids in ((0,0,0,0), (0,1,1,1)):
        try:
            servo_placement(set(range(4)), {n:(0,v) for n,v in enumerate(ids)},
                            {n:(0,0,0) for n in range(4)})
        except RuntimeError:
            continue
        raise AssertionError("no separate I/O lane")
    assert count==96
    print("SERVO_PLACEMENT layouts=97 refused=2",flush=True)


def engine_mask(mask,layout,shared,lanes):
    # Give the emulator event loop and its helpers one inherited home.
    # The separately launched observer never leaves the service core.
    need(len(mask)==4 and set(layout)==mask and len(lanes)==4 and len(shared)==2
         and 0 in shared and len(set(layout.values()))==2,"engine topology")
    desk,ctrl,model,vision=lanes
    need(len(desk)==len(ctrl)==len(model)==1 and desk|model==shared and
         not ctrl&shared and ctrl<=mask and vision==mask-shared-ctrl and
         shared=={i for i in mask if layout[i]==layout[0]},"engine isolation")
    io=mask-shared-ctrl
    need(len(io)==1 and io==vision and not io&ctrl,"engine sibling")
    return io


def engine_controls():
    import itertools
    mask={0,1,2,3}
    good=0
    for a,b,c,d in itertools.permutations(mask):
        if a!=0: continue
        topology={i:(0,int(i in {c,d})) for i in mask}
        for x,y in ((a,b),(b,a)):
            plan=({x},{c},{y},{d})
            assert engine_mask(mask,topology,{a,b},plan)=={d}
            good+=1
    base=({0},{2},{1},{3})
    layout={i:(0,i//2) for i in mask}
    bad=[(mask-{3},layout,{0,1},base),(mask,layout,{0,3},base),
         (mask,layout,{0,1},base[:3]),(mask,dict(layout,extra=(0,0)),{0,1},base),
         (mask,{n:(0,0) for n in mask},{0,1},base)]
    for i,v in [(0,{1}),(1,{1}),(1,{2,3}),(2,{3}),(3,mask),(3,{0,1})]:
        bad.append((mask,layout,{0,1},base[:i]+(v,)+base[i+1:]))
    for i,v in [(3,{2}),(3,mask-{2}),(1,{3})]:
        bad.append((mask,layout,{0,1},base[:i]+(v,)+base[i+1:]))
    for case in bad:
        try:
            engine_mask(*case)
        except RuntimeError:
            continue
        raise AssertionError("accepted unsafe engine mask")
    assert (good,len(bad))==(12,14)
    print("ENGINE_LAYOUTS valid=12 refused=14",flush=True)


def restore_observer(shared):
    os.sched_setaffinity(0,shared)
    need(os.sched_getaffinity(0)==shared,"observer not restored")


def controller_core(mask,layout,shared,lanes):
    # Check the four original roles before assigning the two physical cores.
    # The controller may move to the camera's logical CPU. Keep the
    # emulator I/O pool and observer away from this pair.
    home=distinct_lanes(mask,layout,shared,lanes)
    desk,pair,model,vision=control_pair(mask,layout,shared,home)
    need(len(mask)==4 and mask==set(range(4)) and 0 in shared and pair==home[1]|home[3]
         and desk==home[0] and model==home[2] and vision==home[3]
         and len(vision)==1 and pair-vision==home[1]
         and len(desk)==len(model)==1 and len(pair)==2 and desk|model==shared
         and pair.isdisjoint(shared),"unverified controller core")
    # Let the boot CPU load all workers without also hosting the
    # event loop. The latter still stays on the single service core.
    return (desk,pair,model,vision),set(model)


def last_cpu(record,tid,allowed):
    # /proc/<pid>/task/<tid>/stat field 39 is the last processor.
    # comm can contain spaces and ')'. Field 3 starts after the last ')'.
    need(type(record) is str and 0<len(record)<8192 and record.startswith(str(tid)+" (")
         and ") " in record and type(tid) is int and tid>0,"bad stat header")
    fields=record.rsplit(") ",1)[1].split()
    need(len(fields)>=37 and len(fields[0])==1 and fields[0] in "RSDTtWPI"
         and re.fullmatch("[0-9]{1,4}",fields[36]),"bad processor record")
    cpu=int(fields[36])
    need(cpu in allowed,"last CPU outside controller core")
    return cpu


def handoff_layout(lanes,services,engine):
    desk,pair,model,cam=lanes
    need(len(services)==2 and 0 in services and model==engine and len(engine)==1
         and len(desk)==1 and desk.isdisjoint(engine) and desk|model==services and pair==set(range(4))-services
         and len(cam)==1 and cam<pair, "camera handoff plan")
    return desk,pair,model,set(services)


def sole_start(pair_plan,services,engine):
    desk,pair,model,cam=pair_plan
    handoff_layout(pair_plan,services,engine)
    home=pair-cam
    need(len(home)==1 and cam.isdisjoint(home) and
         pair==home|cam and len(home|services|cam)==4,"missing fixed home")
    return desk,home,model,cam


def sole_handoff(lanes,services,engine):
    desk,home,model,cam=lanes
    need(len(home)==1 and len(cam)==1 and home.isdisjoint(cam),"distinct home")
    pair=(desk,home|cam,model,cam)
    need(sole_start(pair,services,engine)==lanes,"fixed home changed")
    post=handoff_layout(pair,services,engine)
    plan=(desk,home,model,post[3])
    need(set.union(*plan)==set(range(4))-cam and
         home.isdisjoint(services) and cam.isdisjoint(services),
         "sibling must be vacated")
    return plan


def sole_controls():
    import itertools
    ok=bad=0
    for a,b,c,d in itertools.permutations(range(4)):
        if 0 not in (a,b):
            continue
        service={a,b}
        lanes=sole_start(({a},{c,d},{b},{d}),service,{b})
        need(lanes==({a},{c},{b},{d}) and
             sole_handoff(lanes,service,{b})==({a},{c},{b},service),
             "unmoved home")
        ok+=1
        for i in range(4):
            for mask in (set(),{a},{b},{c},{d},{4},{a,b},{c,d}):
                if mask==lanes[i]:
                    continue
                wrong=tuple(mask if j==i else lane for j,lane in enumerate(lanes))
                try:
                    sole_handoff(wrong,service,{b})
                except RuntimeError:
                    bad+=1
                else:
                    raise AssertionError("unsafe fixed home")
    need((ok,bad)==(12,336),"fixed placement coverage")
    print("SOLE_HOME valid=12 refused=336",flush=True)


def keep_camera(lanes,services,engine,current):
    # Validate the original role relationship, without installing the
    # alternate camera placement. All four CPU affinities must match.
    desk,home,model,cam=lanes
    need(sole_start((desk,home|cam,model,cam),services,engine)==lanes
         and len(home)==len(cam)==1 and home.isdisjoint(cam)
         and set.union(*lanes)==set(range(4)) and current==lanes,
         "vCPU mask changed before arm")
    return lanes


def desktop_observer(lanes, services, engine, current):
    # This test changes only the calling observer after loading. Keep
    # the original four vCPUs on their verified singleton masks.
    desk, ctrl, model, camera = keep_camera(lanes, services, engine, lanes)
    need(current == services == (desk | engine) and model == engine and
         len(desk) == 1 and desk.isdisjoint(engine | ctrl | camera),
         "observer role does not match the launch plan")
    return set(desk)


def observer_controls():
    import itertools
    valid = denied = 0
    for a,b,c,d in itertools.permutations(range(4)):
        if 0 not in (a,b):
            continue
        plan = ({a},{c},{b},{d})
        services = {a,b}
        checked = desktop_observer(plan,services,{b},services)
        need(checked == {a} and checked is not plan[0], "observer primary")
        valid += 1
        for changed in (set(),{a},{b},{c},{d},{a,b,c},{a,b,d},{a,b,9}):
            try:
                desktop_observer(plan,services,{b},changed)
            except RuntimeError:
                denied += 1
            else:
                raise AssertionError("observer accepted a different calling mask")
    need((valid,denied)==(12,96), "observer mask controls")
    print("OBSERVER_CONTROLS accepted=12 denied=96",flush=True)


def retained_controls():
    import itertools
    ok=bad=0
    for a,b,c,d in itertools.permutations(range(4)):
        if 0 not in (a,b):
            continue
        lanes=({a},{c},{b},{d})
        need(keep_camera(lanes,{a,b},{b},lanes)==lanes,
             "camera must stay on its own logical CPU")
        ok+=1
        for i in range(4):
            for mask in (set(),{a},{b},{c},{d},{4},{a,b},{c,d}):
                if mask==lanes[i]:
                    continue
                wrong=tuple(mask if j==i else lane for j,lane in enumerate(lanes))
                for planned in (lanes,wrong):
                    try:
                        keep_camera(planned,{a,b},{b},wrong)
                    except RuntimeError:
                        bad+=1
                    else:
                        raise AssertionError("changed role admitted")
    need((ok,bad)==(12,672),"unchanged vCPU plan coverage")
    print("KEEP_CAMERA valid=12 refused=672",flush=True)


def paired_plan(lanes,services,engine,current,selected):
    # Keep the camera fixed. No other emulator thread on the primary.
    # Only the normal scheduler may place the controller on the sibling.
    fixed=sole_start(lanes,services,engine)
    keep_camera(fixed,services,engine,fixed)
    need(lanes==current and len(lanes[1])==2 and lanes[3]<lanes[1] and
         lanes[1].isdisjoint(services) and lanes[1]-lanes[3]==fixed[1]=={selected},
         "invalid pair with fixed camera")
    return lanes


def sibling_list(mask):
    if len(mask)==1:
        return str(next(iter(mask)))
    a,b=sorted(mask)
    return f"{a}-{b}" if b==a+1 else f"{a},{b}"


def core_totals(mask,primary,files):
    readings=host_counts(mask,files.get(0,"schedstat"))
    need(len(readings)==2, "two logical CPUs")
    need(primary in readings, "controller survey")
    return tuple(map(sum,zip(*readings.values()))),tuple(readings[primary])


def paired_controls():
    import itertools
    need(sibling_list({2})=='2' and sibling_list({2,3})=='2-3' and sibling_list({1,3})=='1,3', 'CPU list encoding')
    ok=bad=0
    for a,b,c,d in itertools.permutations(range(4)):
        if 0 not in (a,b):
            continue
        lanes=({a},{c,d},{b},{d})
        need(paired_plan(lanes,{a,b},{b},lanes,c)==lanes,
             "camera must stay on its own logical CPU")
        ok+=1
        for i in range(4):
            for mask in (set(),{a},{b},{c},{d},{4},{a,b},{c,d}):
                if mask==lanes[i]:
                    continue
                wrong=tuple(mask if j==i else lane for j,lane in enumerate(lanes))
                for planned in (lanes,wrong):
                    try:
                        paired_plan(planned,{a,b},{b},wrong,c)
                    except RuntimeError:
                        bad+=1
                    else:
                        raise AssertionError("changed role admitted")
    need((ok,bad)==(12,672),"unchanged vCPU plan coverage")
    print("PAIR_CONTROLS valid=12 refused=672",flush=True)


def camera_loaded(log):
    stamp=rb"\[ONBOARD\] loaded_ms=\[Some\((\d+)\), Some\((\d+)\), Some\((\d+)\)\]"
    found=re.findall(stamp,log)
    if not found:
        return None
    need(len(found)==log.count(b"[ONBOARD] loaded_ms=")==1,"ambiguous load")
    values=[int(t) for t in found[0]]
    need(values==sorted(values) and values[-1]<3000,"late load")
    return values


def handoff_controls():
    import itertools
    ok=bad=foreign=0
    for a,b,c,d in itertools.permutations(range(4)):
        if 0 not in {a,b}:
            continue
        lanes=({a},{c,d},{b},{d})
        service={a,b}
        plan=handoff_layout(lanes,service,{b})
        for denied in (set(), {a}, {c}, {d}, {a,b}, {b,c}, {4}):
            try:
                handoff_layout(lanes,service,denied)
            except RuntimeError:
                foreign+=1
            else:
                raise AssertionError("invalid service placement accepted")
        need(plan[:3]==lanes[:3] and plan[3]==service and
             lanes[3]=={d} and plan[3].isdisjoint(plan[1]),"camera isolation")
        ok+=1
        for i in range(4):
            wrong=list(lanes)
            wrong[i]=wrong[(i+1)%4]
            try:
                handoff_layout(wrong,service,{b})
            except RuntimeError:
                bad+=1
            else:
                raise AssertionError("invalid transition accepted")
    prefix=b"[ONBOARD] loaded_ms="
    good=prefix+b"[Some(0), Some(1), Some(2999)]"
    need((ok,bad)==(12,48) and camera_loaded(good)==[0,1,2999] and
         camera_loaded(good[:-1]) is None and camera_loaded(prefix+b"[None]") is None,
         "load or mapping controls")
    for data in (good+good,good.replace(b"2999",b"3000"),good.replace(b"(0)",b"(2)")):
        try:
            camera_loaded(data)
        except RuntimeError:
            pass
        else:
            raise AssertionError("unsafe camera transition")
    need(foreign==84, "service mask coverage")
    print("MODEL_IO controls=84 handoff=12",flush=True)
    print("HANDOFF_CONTROLS valid=12 refused=48 parse=6",flush=True)


def controller_core_tests():
    import itertools
    ok=bad=0
    for shape in ((0,0,1,1),(0,1,0,1),(0,1,1,0)):
        layout={i:(0,v) for i,v in enumerate(shape)}
        for order in itertools.permutations(range(4)):
            rank={i:(j,1,1) for j,i in enumerate(order)}
            shared,base=balanced_services(set(layout),layout,rank)
            lanes,io=controller_core(set(layout),layout,shared,base)
            assert lanes[1]=={i for i in layout if shape[i]!=shape[0]}
            assert lanes[3]==base[3] and len(lanes[3])==1 and lanes[3]<lanes[1]
            assert lanes[1]-lanes[3]==base[1] and io==lanes[2] and io.isdisjoint(lanes[0]) and lanes[0]|lanes[2]==shared
            ok+=1
            for i in range(4):
                shifted=list(base)
                shifted[i]=set(base[(i+1)%4])
                try:
                    controller_core(set(layout),layout,shared,shifted)
                except RuntimeError:
                    bad+=1
                else:
                    raise AssertionError("overlapping physical core")
    line="43 (worker ) 1) S "+"0 "*35
    for cpu in (2,3):
        need(last_cpu(line+str(cpu)+" 18 30\n",43,{2,3})==cpu,"comm parsing")
    denied=0
    for s in [line+"1",line+"-3",line+"2x",line, line+"3.0",
              line.replace("43 (","44 (")+"3",line.replace(") S ",") X ")+"2",None]:
        try:
            last_cpu(s,43,{2,3})
        except RuntimeError:
            denied+=1
        else:
            raise AssertionError("invalid control task status")
    need((ok,bad,denied)==(72,288,8),"control core tests")
    print("CORE_CONTROLS valid=72 refused=288 stat=2 denied=8",flush=True)


@contextlib.contextmanager
def workers():
    before = os.sched_getaffinity(0)
    layout = core_layout(before)
    servo_placement_controls()
    pair_controls()
    separate_camera_controls()
    dedicated_controls()
    dispatch_controls()
    reserved_controls()
    distinct_controls()
    engine_controls()
    controller_core_tests()
    handoff_controls()
    sole_controls()
    retained_controls()
    observer_controls()
    cohort_controls()
    paired_controls()
    counter_controls()
    # Let package creation and first-touch interpreter work settle before
    # one fixed survey. The guest clock starts later, once, at its own arm.
    # The duration is fixed before any observation. Neither the CPU
    # deltas nor their rate can choose a host or delay the start.
    def total_by_cpu():
        return host_counts(before,Path("/proc/schedstat").read_text())
    long_controls()
    quick_controls()
    sample_ns=2_000_000_000
    print("FIXED_PROFILE samples=6 period_ns=2000000000 pad_ns=2000000000 entry_ns=4000000000",flush=True)
    background=[]
    previous_cpu=total_by_cpu()
    for window in range(6):
        then_ns=time.monotonic_ns()
        time.sleep(sample_ns/1e9)
        span_ns=time.monotonic_ns()-then_ns
        next_cpu=total_by_cpu()
        differences=[[n,*(b-a for a,b in zip(previous_cpu[n],next_cpu[n]))] for n in sorted(before)]
        need(len(differences)==4 and span_ns>=sample_ns and
             all(len(vec)==4 and min(vec)>=0 for vec in differences),"prelaunch accounting")
        print("POST_BUILD",window,span_ns,json.dumps(differences,separators=(",",":")),flush=True)
        background.append((span_ns,differences))
        previous_cpu=next_cpu
    pad_start=time.monotonic_ns()
    time.sleep(2)
    pad_ns=time.monotonic_ns()-pad_start
    need(pad_ns>=2_000_000_000,"prelaunch pad")
    print("FIXED_PAD",pad_ns,flush=True)
    free = re.findall(r"^MemAvailable: +([0-9]+) kB$", Path("/proc/meminfo").read_text(), re.M)
    need(len(free)==1 and int(free[0]) >= 3*1024*1024, "insufficient software runner memory")
    prior = lane_survey(before)
    active = service_probe(before,layout,prior)
    service,choice=long_survey(before,layout,active,background,sample_ns=sample_ns)
    print("LOAD_CHOICE",*choice,flush=True)
    shared, lanes = balanced_services(before, layout, service)
    need(lanes[1]=={min((n for n in before if n not in shared),key=lambda n:(service[n],-n))},
         "live probe selection")
    print("SERVICE_CPU",sorted(shared),"prealloc_mib",1024,"available_kib",free[0],flush=True)
    need(0 not in lanes[1], "boot CPU isolation")
    ctrl, = lanes[1]
    need(shared and all(layout[c] != layout[ctrl] for c in shared),
         "auxiliary work on controller core")
    lanes,io=controller_core(before,layout,shared,lanes)
    paired_plan(lanes,shared,io,lanes,ctrl)
    lanes=sole_start(lanes,shared,io)
    need(lanes[1]=={ctrl},"surveyed home")
    need(io==lanes[2] and io.isdisjoint(lanes[0]|lanes[1]) and
         io|lanes[0]==shared, "unexpected service pairing")
    print("SERVICE_PAIR desktop",next(iter(lanes[0])),"model_io",next(iter(io)),flush=True)
    print("CAM_LANES",ctrl,"control",sorted(lanes[1]),"services",sorted(shared),flush=True)
    print("OBSERVER_MASK physical_core_excluded=true ram_prefaulted=true planned",
          sorted(shared), "servo",sorted(lanes[1]), "camera",sorted(lanes[3]), flush=True)
    print("CONTROL_AFFINITY avoid_cpu0=true checked_layouts=96", flush=True)
    pressure = job_pressure()
    try:
        os.sched_setaffinity(0, shared)
        need(os.sched_getaffinity(0)==shared, "harness placement")
        yield shared, lanes, io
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


def fair_quantum(current, lane, leader):
    # Keep the servo's inherited normal fair slice, including the check
    # that the original policy, clamps and weight are ordinary. Do not
    # request a longer quantum, different policy, or higher priority.
    shared = shorter_slice(current)
    need(type(leader) is bool and type(lane) is int and 0 <= lane < 4, "worker tag")
    return current if not leader and lane == 1 else shared


def request_quantum(current, lane, leader):
    # Preserve the ordinary policy, priority, weight, clamps and all
    # service-role decisions. A time slice is a request, not a deadline.
    prior=fair_quantum(current,lane,leader)
    if leader or lane!=1:
        return prior
    return (*prior[:5],min(prior[5],100_000),*prior[6:])


def event_request(current,lane,leader):
    # Same policy and weights. Request a shorter fair slice only for
    # the already identified event loop. The model keeps its old slice.
    prior=request_quantum(current,lane,leader)
    if not leader:
        return prior
    return (*prior[:5],min(100_000,prior[5]),*prior[6:])


def event_controls(good):
    checked=refused=0
    for duration in (1,99_999,100_000,100_001,249_999,250_000,250_001,2_100_000):
        for nice in (-20,0,1,19):
            raw=(*good[:3],nice,0,duration,*good[6:])
            for n in range(4):
                for role in (False,True):
                    want=100000 if role or n==1 else 250000
                    got=event_request(raw,n,role)
                    need(got==(*raw[:5],min(duration,want),*raw[6:]),"event worker slice")
                    checked+=1
    bad=[(good,l,r) for l,r in [(-1,True),(4,True),(True,True),(1,1)]]
    for i,v in enumerate((48,1,1,20,1,0,1,1,1025,1025)):
        invalid=list(good)
        invalid[i]=v
        bad.append((tuple(invalid),1,True))
    for args in bad:
        try:event_request(*args)
        except RuntimeError:refused+=1
        else:raise AssertionError("invalid event attributes")
    need((checked,refused)==(256,14),"event controls")
    print("EVENT_CONTROLS checked=256 refused=14 cap_ns=100000",flush=True)


def request_controls(good):
    cases=refused=0
    for value in (1,99_999,100_000,100_001,249_999,250_000,250_001,2_100_000):
        for nice in (-20,0,1,19):
            raw=(*good[:3],nice,0,value,*good[6:])
            for lane in range(4):
                for leader in (False,True):
                    chosen=request_quantum(raw,lane,leader)
                    cap=100000 if not leader and lane==1 else 250000
                    need(chosen[:5]+chosen[6:]==raw[:5]+raw[6:] and
                         chosen[5]==(value if value<=cap else cap),"slice field changed")
                    cases+=1
    bad=[]
    for i,value in enumerate((48,1,1,20,1,0,1,1,1025,1025)):
        current=list(good)
        current[i]=value
        bad.append((tuple(current),1,False))
    for lane,leader in [(-1,False),(4,False),(True,False),(1,0)]:
        bad.append((good,lane,leader))
    for trial in bad:
        try: request_quantum(*trial)
        except RuntimeError:refused+=1
        else:raise AssertionError("invalid normal slice request")
    need((cases,refused)==(256,14),"slice control count")
    print("REQUEST_CONTROLS checked=256 refused=14 cap_ns=100000",flush=True)


def slice_controls():
    good = (56, os.SCHED_OTHER, 0, 0, 0, 2800000, 0, 0, 0, 1024)
    cases = 0
    for duration in (100000,250000,700000,2800000):
        for nice in (-20,0,10,19):
            test = (*good[:3],nice,0,duration,*good[6:])
            want = shorter_slice(test)
            assert fair_quantum(test, 1, False)==test
            assert fair_quantum(test, 1, True)==want
            assert all(fair_quantum(test, lane, False)==want for lane in (0,2,3))
            assert want[5] == min(250000,duration)
            assert test[:5]+test[6:] == want[:5]+want[6:]
            cases += 1
    for i, value in enumerate((48,1,1,20,1,0,100,100,1025,1025)):
        bad = list(good)
        bad[i] = value
        try:
            fair_quantum(tuple(bad), 1, False)
        except RuntimeError:
            continue
        raise AssertionError("invalid scheduling input")
    assert cases == 16
    for lane,leader in [(-1,False),(4,False),(True,False),(1,0)]:
        try:
            fair_quantum(good,lane,leader)
        except RuntimeError:
            continue
        raise AssertionError("bad scheduler subject")
    print("DEFAULT_CONTROLS verified=80 refused=14",flush=True)
    print("SLICE_CONTROLS verified=16 refused=10", flush=True)
    request_controls(good)
    event_controls(good)


def cohort_member(status, pid, tid, cpu, uid):
    # Read the kernel's CPU list on the owned task path, not by global TID.
    expected={"Tgid":str(pid), "Pid":str(tid), "Uid":" ".join([str(uid)]*4),
              "Cpus_allowed_list":str(cpu)}
    actual={}
    for line in status.splitlines():
        key,sep,raw=line.partition(":")
        if key in expected:
            need(sep and key not in actual, "duplicate cohort field")
            actual[key]=" ".join(raw.split())
    need(actual==expected, "owned cohort identity or affinity")


def cohort_controls():
    good="Tgid:\t71\nPid:\t73\nUid:\t44 44 44 44\nCpus_allowed_list:\t3\n"
    cohort_member(good,71,73,3,44)
    bad=[good+good,good.replace("71","72"),good.replace("73","72"),
         good.replace("44 44","44 45"),good.replace("\t3","\t2"),
         good.replace("\t3","\t2-3"),good.split("Cpus_allowed_list")[0]]
    for x in bad:
        try:
            cohort_member(x,71,73,3,44)
        except RuntimeError:
            continue
        raise RuntimeError("unexpected cohort admission")
    print("COHORT_CONTROLS accepted 1 rejected",len(bad),flush=True)


def refreshed(fd, seek=os.lseek, chunk=os.read):
    # Procfs sequential files must be rewound and read through EOF.
    # A short read alone never establishes that the snapshot is complete.
    need(seek(fd,0,os.SEEK_SET)==0, "counter rewind")
    out=chunk(fd,8192)
    need(out, "empty counter")
    while True:
        need(len(out)<=65536, "counter size")
        rest=chunk(fd,min(8192,65537-len(out)))
        if not rest:
            break
        out+=rest
    need(out.endswith(b"\n") and b"\x00" not in out, "counter truncation")
    return out.decode("utf-8")


def counter_controls():
    def sample(parts,offset=0):
        calls=[]
        it=iter(parts)
        def rewind(fd,n,whence):
            calls.append((fd,n,whence))
            return offset
        def take(fd,n):
            assert calls==[(99,0,os.SEEK_SET)] and fd==99 and 1<=n<=8192
            b=next(it)
            assert len(b)<=n
            return b
        return refreshed(99,rewind,take)
    assert sample([b"1 2 3\n",b"4",b"\n",b""])=="1 2 3\n4\n"
    assert sample([b"9\n",b""])=="9\n"
    assert len(sample([b"7"*8192]*7+[b"9"*8191+b"\n",b""]))==65536
    bad=[([b"",b""],0),([b"1 2",b""],0),([b"a\0\n",b""],0),
         ([b"8"*8192]*8+[b"\n"],0),([b"z\n",b""],1),([b"\xff\n",b""],0)]
    for parts,offset in bad:
        try:
            sample(parts,offset)
        except (RuntimeError,UnicodeDecodeError):
            continue
        raise RuntimeError("counter accepted malformed input")
    print("READER_CONTROLS complete=3 rejected=6",flush=True)


class CounterFiles:
    # Never expose handles to the child. Retain the task identity and
    # singleton affinity checks on both sides of all live observations.
    def __init__(self, stack, base, ids, leader):
        self.fds={}
        self.reads={}
        self.cpu=0
        specs={1:("schedstat","status","stat"),2:("schedstat","status"),
               3:("schedstat",),4:("schedstat","status")}
        workers={**ids,4:leader}
        for lane,names in specs.items():
            for name in names:
                self.bind(stack,(workers[lane],name),base/str(workers[lane])/name)
        self.bind(stack,(0,"schedstat"),Path("/proc/schedstat"))
        need(len(self.fds)==9,"counter set")

    def bind(self,stack,key,path):
        need(key not in self.fds,"duplicate counter")
        fd=os.open(path,os.O_RDONLY|os.O_NOFOLLOW|os.O_CLOEXEC)
        stack.callback(os.close,fd)
        md=os.fstat(fd)
        need(stat.S_ISREG(md.st_mode) and os.path.samestat(md,path.lstat())
             and not os.get_inheritable(fd),"counter identity")
        self.fds[key]=(fd,path)
        self.reads[key]=0

    def get(self,tid,name):
        key=(tid,name)
        value=refreshed(self.fds[key][0])
        self.reads[key]+=1
        return value

    def finish(self,control,total,dense):
        need(total>=dense>1 and self.cpu>0,"counter sampling time")
        for key,(fd,path) in self.fds.items():
            tid,name=key
            need(os.path.samestat(os.fstat(fd),path.lstat()),"counter changed")
            count=total if tid==control else 2*dense if tid==0 else dense
            need(self.reads[key]==count,"counter coverage")
        n=sum(self.reads.values())
        need(n==3*total+7*dense,"counter count")
        print("READER_COST pinned",len(self.fds),"total",total,"dense",dense,
              "refresh",n,"thread_ns",self.cpu,flush=True)


class Placement:
    def __init__(self, child, masks, stack):
        self.stack=stack
        self.child = child
        self.shared, self.lanes, self.io = masks
        self.tasks = {}
        self.residence = []
        self.cohort = []
        self.events = []
        self.dense_count = 0
        self.released = False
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

    def fair(self, start, leader=False, lane=1):
        # Linux x86-64 native ABI. Never change the policy, weight, clamps
        # or priority. A failed call terminates this run with no retry.
        import ctypes as ct
        need(sys.platform=="linux" and os.uname().machine=="x86_64" and
             struct.calcsize("P")==8 and ct.sizeof(ct.c_long)==8, "scheduler ABI")
        if leader:
            tid = self.child.pid
            anchor, mask = self.leader_key, self.io
            prefix = "IO_"
        else:
            [tid] = [key for key,(n,_) in self.tasks.items() if n==lane]
            anchor, mask = self.tasks[tid][1], self.lanes[lane]
            prefix = "" if lane == 1 else "VCPU%d_" % lane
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
            self.scheduling[tid] = event_request(current, lane, leader)
            if leader:
                print("EVENT_REQUEST",current[5],"requested",self.scheduling[tid][5],
                      "policy",current[1],flush=True)
            if not leader and lane == 1:
                target=self.scheduling[tid]
                need(target[5]<=current[5] and target[:5]+target[6:]==current[:5]+current[6:],
                     "controller fields")
                print("CONTROL_REQUEST",current[5],"requested",target[5],"policy",current[1],flush=True)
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
            need(os.sched_getaffinity(tid)==self.io, "inherited worker mask")
            self.tasks[tid] = n,key
        for tid, (n,key) in self.tasks.items():
            need(os.path.samestat(key,self.owned(tid)), "changed vCPU")
            if n==1:
                home=self.lanes[1]
                need(sole_handoff(self.lanes,self.shared,self.io)[1]==home and
                     home.isdisjoint(self.shared|self.io|self.lanes[3]),"control home")
                os.sched_setaffinity(tid,home)
                need(os.path.samestat(key,self.owned(tid)) and os.sched_getaffinity(tid)==home,
                     "controller bootstrap placement")
                self.primary,=home
                print("INITIAL_HOME",self.primary,flush=True)
            os.sched_setaffinity(tid,self.lanes[n])
            need(os.path.samestat(key,self.owned(tid)), "vCPU disappeared")
        self.leader_key = self.owned_leader()
        self.scheduling = {}
        for lane in (1,0,2,3):
            self.fair(True, lane=lane)
        self.fair(True, leader=True)
        self.files=CounterFiles(self.stack,self.base,ids,self.child.pid)
        self.control_tid=ids[1]
        self.wake=WakeTrace(self.files,self.control_tid,self.lanes[1])
        self.wake.channel=WaitChannel(self.stack,self.base/str(self.control_tid),
                                      self.tasks[self.control_tid][1])
        self.before = self.snapshot()
        print("CPU_MAP guest", [sorted(x) for x in self.lanes],
              "shared",sorted(self.shared),flush=True)

    def confirm_camera(self, feed, loaded):
        # Camera keeps the sibling. The main loop and observer continue
        # to use the service core only. This is still a pre-arm barrier.
        def pending():
            need(self.child.poll() is None and not self.released and
                 os.fstat(feed.fileno()).st_size==0,"missed pre-arm boundary")
        pending()
        masks={}
        for tid,(lane,anchor) in self.tasks.items():
            need(os.path.samestat(anchor,self.owned(tid)) and lane not in masks,
                 "invalid vCPU at arm")
            masks[lane]=os.sched_getaffinity(tid)
            need(os.path.samestat(anchor,self.owned(tid)),"changed vCPU at arm")
        need(set(masks)==set(range(4)),"worker count at arm")
        plan=keep_camera(self.lanes,self.shared,self.io,tuple(masks[i] for i in range(4)))
        need(plan[1]=={self.primary}, "surveyed home at arm")
        observer=desktop_observer(plan,self.shared,self.io,os.sched_getaffinity(0))
        pending()
        os.sched_setaffinity(0,observer)
        need(os.sched_getaffinity(0)==observer==self.lanes[0],
             "observer placement at arm")
        self.shared=observer
        pending()
        print("OBSERVER_DESKTOP",next(iter(observer)),flush=True)
        self.released=True
        print("CAMERA_CONFIRMED",loaded,"prearm_bytes",0,
              "steady",[sorted(x) for x in plan],flush=True)

    def snapshot(self):
        need(self.child.poll() is None and os.sched_getaffinity(0)==self.shared,
             "private processors")
        stats = {}
        helpers = 0
        for name in os.listdir(self.base):
            tid = int(name)
            try:
                actual = os.sched_getaffinity(tid)
            except ProcessLookupError:
                need(tid not in self.tasks,"lost worker")
                continue
            if tid not in self.tasks:
                if actual != self.io:
                    # The task path comes only from the owned live child's task list.
                    # Preserve the original refusal. No helper is moved or signalled.
                    print("AUX_MASK_FAILURE", "member", (self.base/name).is_dir(),
                          "main", tid == self.child.pid, "seen", sorted(actual),
                          "allowed", sorted(self.io), flush=True)
                need(actual == self.io, "unexpected QEMU placement")
                helpers += 1
                continue
            n,key = self.tasks[tid]
            need(os.path.samestat(key, self.owned(tid)) and actual==self.lanes[n],
                 "worker placement changed")
            info = (self.base/name/"schedstat").read_text()
            stats[n] = list(map(int, info.split()))
            need(len(stats[n])==3, "worker run counters")
        need(sorted(stats)==[0,1,2,3] and helpers>=1, "worker census")
        need(os.path.samestat(self.leader_key,self.owned_leader()) and
             os.sched_getaffinity(self.child.pid)==self.io,"changed leader")
        print("ENGINE_CENSUS",next(iter(self.io)),helpers,flush=True)
        return stats

    def sample_members(self):
        pid=self.child.pid
        uid=os.getuid()
        need(self.child.poll() is None and uid>0 and self.released and
             os.sched_getaffinity(0)==self.shared and
             self.lanes[1].isdisjoint(self.shared|self.io), "cohort context")
        names=os.listdir(self.base)
        need(5<=len(names)<=128, "owned thread count")
        stable=set()
        gone=0
        for name in names:
            tid=int(name)
            base=self.base/name
            anchor=None
            mask=self.io
            if tid in self.tasks:
                lane,anchor=self.tasks[tid]
                mask=self.lanes[lane]
            elif tid==pid:
                anchor=self.leader_key
            cpu=sibling_list(mask)
            try:
                key=base.stat()
                status=(base/"status").read_text()
                after=base.stat()
            except (FileNotFoundError,ProcessLookupError):
                need(anchor is None, "missing fixed member")
                gone+=1
                continue
            need(os.path.samestat(key,after) and (anchor is None or os.path.samestat(anchor,key)),
                 "cohort membership changed")
            cohort_member(status,pid,tid,cpu,uid)
            stable.add(tid)
        need(self.child.poll() is None and set(self.tasks)|{pid}<=stable and
             len(stable)+gone==len(names), "incomplete cohort census")
        return len(stable)-len(self.tasks),gone

    def event_sample(self,idx,origin):
        # Only two already identified, owned subjects. Both have the
        # same singleton affinity. No command line or identity is emitted.
        pid=self.child.pid
        [model]=[tid for tid,(lane,_) in self.tasks.items() if lane==2]
        need(self.child.poll() is None and pid not in self.tasks and
             self.lanes[2]==self.io and len(self.io)==1,"event pairing")
        def one(tid,key):
            p=self.base/str(tid)
            def same():
                need(os.path.samestat(key,p.stat()) and os.sched_getaffinity(tid)==self.io,
                     "event identity")
            same()
            state=tuple(int(x) for x in self.files.get(tid,"schedstat").split())
            [invol]=[int(x.split(":",1)[1]) for x in self.files.get(tid,"status").splitlines()
                     if x.startswith("nonvoluntary_ctxt_switches:")]
            same()
            need(len(state)==3 and min(*state,invol)>=0,"event counters")
            return (*state,invol)
        start=time.monotonic_ns()
        a=one(pid,self.leader_key)
        mid=time.monotonic_ns()
        b=one(model,self.tasks[model][1])
        end=time.monotonic_ns()
        need(self.child.poll() is None and origin<=start<=mid<=end,"event bracket")
        self.events.append((idx,start-origin,mid-origin,end-origin,*a,*b))

    def export_events(self):
        need(len(self.events)==len(self.cohort)==self.dense_count>=2,"event coverage")
        rows=[]
        first=prior=self.events[0][4:]
        for event,proof in zip(self.events,self.cohort):
            idx,start,mid,end=event[:4]
            now=event[4:]
            need(idx==proof[0] and proof[2]<=start<=mid<=end<=proof[3] and
                 len(now)==8 and all(0<=a<=b<2**64 for a,b in zip(prior,now)),
                 "event order")
            rows.append([idx,start,mid,end,*(n-b for n,b in zip(now,first))])
            prior=now
        raw=json.dumps(rows,separators=(",",":")).encode("ascii")
        buf=base64.b64encode(zlib.compress(raw,9)).decode("ascii")
        print("EVENT_HOST",len(rows),digest(raw),len(buf))
        for offset in range(0,len(buf),3000):
            print("EVENT_TRACE",offset,buf[offset:offset+3000])

    def export_cohort(self):
        rows=self.cohort
        need(2<=len(rows)<=16384 and len(rows)==self.dense_count, "cohort count")
        # Emit deltas from a common first observation, never task IDs,
        # absolute clocks, CPU totals, names or any raw process records.
        epoch=rows[0][5:8]
        baseline=rows[0][14:17]
        packed=[]
        for i,(idx,t1,t2,t3,t4,*rest) in enumerate(rows):
            need(i==0 or rows[i-1][0]+1==idx,"cohort gap")
            a,b=rest[:3],rest[3:6]
            need(all(0<=x<=y<=z for x,y,z in zip(epoch,a,b)), "processor totals")
            if i:
                need(all(x<=y for x,y in zip(rows[i-1][8:11],a)), "processor rewind")
            sample=rest[9:12]
            prior=rows[i-1][14:17] if i else baseline
            need(len(sample)==3 and all(x<=y for x,y in zip(prior,sample)), "camera rewind")
            packed.append((idx,t1,t2,t3,t4,*(x-y for x,y in zip(a+b,epoch*2)),*rest[6:9],
                           *(x-y for x,y in zip(sample,baseline))))
        print("COHORT_SPLIT two_cpus=2 workers=2 stride=64",flush=True)
        raw=json.dumps(packed,separators=(",",":")).encode("ascii")
        buf=base64.b64encode(zlib.compress(raw,9)).decode("ascii")
        print("COHORT_HOST",len(rows),digest(raw),len(buf))
        for offset in range(0,len(buf),3000):
            print("COHORT_TRACE",offset,buf[offset:offset+3000])
        # The grouped sample alone cannot say which logical processor had
        # other work. Reuse the same reads, storing only relative counts.
        primary=rows[0][17:20]
        split=[]
        for n,row in enumerate(rows):
            a,b=row[17:20],row[20:23]
            need(len(row)==23 and all(0<=l<=m<=r for l,m,r in zip(primary,a,b)),
                 "control processor bracket")
            if n:
                need(all(m<=r for m,r in zip(rows[n-1][20:23],a)),"control processor ordering")
            split.append([row[0],*(x-y for x,y in zip(a+b,primary*2))])
        raw=json.dumps(split,separators=(",",":")).encode("ascii")
        buf=base64.b64encode(zlib.compress(raw,9)).decode("ascii")
        print("LOGICAL_HOST",len(rows),digest(raw),len(buf))
        for offset in range(0,len(buf),3000):
            print("LOGICAL_TRACE",offset,buf[offset:offset+3000])

    def track_control(self, samples, dense):
        # Owned emulator only. Reuse an existing poll and never wake a guest.
        now = time.monotonic_ns()
        if samples and now-samples[-1][0] < (5_000_000 if dense else 35_000_000):
            return
        need(len(samples) < 16384 and self.child.poll() is None, "observer bounds")
        tid,key = next((t,k) for t,(n,k) in self.tasks.items() if n == 1)
        base = self.base/str(tid)
        need(os.path.samestat(key,base.stat()) and os.sched_getaffinity(tid)==self.lanes[1],
             "pinned controller identity")
        if dense:
            cam,cam_key=next((t,k) for t,(n,k) in self.tasks.items() if n==3)
            peer=self.base/str(cam)
            need(os.path.samestat(cam_key,peer.stat()),"camera scheduler identity")
            start=time.monotonic_ns()
            left,cpu_left=core_totals(self.lanes[1]|self.lanes[3],self.primary,self.files)
            pre=time.monotonic_ns()
        counters = tuple(int(x) for x in self.files.get(tid,"schedstat").split())
        if dense:
            camera=tuple(int(x) for x in self.files.get(cam,"schedstat").split())
            self.event_sample(len(samples),now)
            post=time.monotonic_ns()
            right,cpu_right=core_totals(self.lanes[1]|self.lanes[3],self.primary,self.files)
            end=time.monotonic_ns()
            need(len(camera)==3 and min(camera)>=0 and os.path.samestat(cam_key,peer.stat())
                 and os.sched_getaffinity(cam)==self.lanes[3],"camera scheduler counters")
        changes = dict(s.split(":",1) for s in self.files.get(tid,"status").splitlines()
                       if s.startswith(("voluntary_ctxt_switches:", "nonvoluntary_ctxt_switches:")))
        voluntary = int(changes["voluntary_ctxt_switches"])
        involuntary = int(changes["nonvoluntary_ctxt_switches"])
        cpu=last_cpu(self.files.get(tid,"stat"),tid,self.lanes[1])
        need(min(voluntary,involuntary)>=0 and self.child.poll() is None, "switch counters")
        stamp = time.monotonic_ns()
        need(os.path.samestat(key,base.stat()) and len(counters)==3 and min(counters)>=0
             and stamp>=now, "control scheduler sample")
        need(len(self.residence)==len(samples),"controller sample alignment")
        samples.append((now, stamp, *counters, voluntary, involuntary, int(dense)))
        self.residence.append(cpu)
        if dense:
            need(now<=start<=pre<=post<=end<=stamp, "counter bracketing")
            audit=time.monotonic_ns()
            helpers,gone=self.sample_members() if self.dense_count%64==0 else (0,0)
            cost=time.monotonic_ns()-audit
            self.cohort.append((len(samples)-1,start-now,pre-now,post-now,end-now,
                                *left,*right,helpers,gone,cost,*camera,*cpu_left,*cpu_right))
            self.dense_count+=1

    def report(self):
        after = self.snapshot()
        if self.released:
            need(self.shared==self.lanes[0]==os.sched_getaffinity(0),
                 "observer placement at report")
            print("OBSERVER_DONE",next(iter(self.shared)),flush=True)
        self.files.finish(self.control_tid,len(self.residence),self.dense_count)
        self.export_cohort()
        self.export_events()
        if self.wake.origin is not None:
            self.wake.export()
        if self.released:
            print("STEADY_MAP",[sorted(x) for x in self.lanes],flush=True)
        print("CONTROL_RESIDENCE",len(self.residence),"".join(map(str,self.residence)),flush=True)
        for lane in (1,0,2,3):
            self.fair(False, lane=lane)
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
        floor,ceil = (self.command("qom-get",path="/objects/aiosloop",property=prop)
                      for prop in ("thread-pool-min","thread-pool-max"))
        need((floor,ceil)==(4,64),"initial pool attributes")
        print("ENGINE_POOL minimum",floor,"maximum",ceil,"prelaunch",True,flush=True)
        cpus = self.command("query-cpus-fast")
        need(sorted(c["cpu-index"] for c in cpus) == list(range(4)), "cpu topology")
        need(len({c["thread-id"] for c in cpus}) == 4, "MTTCG workers")
        print("TCG virtual_cpus=4 threads=4 network=none vision=onboard M1=onboard", flush=True)
        self.cpu_policy.set(cpus)
        with self.display_peer as peer:
            self.command("getfd",screen=peer,fdname="screen")
            self.command("add_client",protocol="@dbus-display",fdname="screen")
        self.display.start()
        # Fixed separation between allocating the software machine and
        # starting its firmware. All jobs take the same single interval.
        # Counters are descriptive only. They never select a trial.
        mask = set.union(*self.cpu_policy.lanes)
        def host_totals():
            return host_counts(mask, Path("/proc/schedstat").read_text())
        previous = host_totals()
        then = time.monotonic_ns()
        time.sleep(4)
        elapsed = time.monotonic_ns()-then
        latest = host_totals()
        rows = [[n, *(a-b for a,b in zip(latest[n],previous[n]))] for n in sorted(mask)]
        need(len(rows)==4 and all(len(row)==4 and min(row)>=0 for row in rows)
             and elapsed>=4_000_000_000 and self.command("query-status")["status"]=="prelaunch",
             "fixed release interlock")
        print("FIXED_ENTRY",elapsed,json.dumps(rows,separators=(",",":")),flush=True)
        self.command("cont")
        need(self.command("query-status")["running"], "resume state")


def faults(raw):
    base = raw.lower()
    for msg in FAILED:
        need(msg.lower() not in base, "guest failure " + msg.decode())


class SerialWatch:
    # Compare immutable bytes on every read. A failed scan can never
    # replace the last valid snapshot, even if a caller catches the error.
    def __init__(self):
        self.last = None
        self.hits = self.scans = self.reused = self.cpu_ns = 0

    def check(self, raw):
        need(type(raw) is bytes and len(raw) < 2**20, "serial snapshot")
        start = time.thread_time_ns()
        if raw == self.last:
            self.hits += 1
            self.reused += len(raw)
        else:
            faults(raw)
            self.last = raw
            self.scans += 1
        self.cpu_ns += time.thread_time_ns() - start


def serial_controls():
    w = SerialWatch()
    for data in (b"", b"", b"abc", b"abd", b"a", b"", b""):
        w.check(data)
    need((w.scans, w.hits, w.reused) == (5, 2, 0), "first/change/shrink")
    refused = 0
    for msg in FAILED:
        # Starts clean, then faults via same-size rewrite, truncation
        # or completing a marker split across two consecutive reads.
        bad = msg.swapcase()
        for good in (b"." * len(bad), b"." * (len(bad)+1), bad[:-1]):
            w = SerialWatch()
            w.check(good)
            w.check(bytes(bytearray(good)))
            for _ in range(2):
                try:
                    w.check(bad)
                except RuntimeError as err:
                    need(str(err) == "guest failure " + msg.decode(), "wrong serial refusal")
                    refused += 1
                else:
                    raise AssertionError("missed serial failure")
            need(w.last == good and (w.scans, w.hits, w.reused) == (1, 1, len(good)),
                 "invalid cached bytes")
    for data in (b"x" * (2**20), bytearray(b"x"), None):
        try:
            w.check(data)
        except RuntimeError as err:
            need(str(err) == "serial snapshot", "wrong snapshot refusal")
        else:
            raise AssertionError("unsafe serial buffer")
    need(refused == len(FAILED) * 6 == 120, "serial markers")
    print("SERIAL_CONTROLS markers=20 refused=120 invalid=3", flush=True)


def full_timer(raw,count,slow,rows):
    fmt=rb"^\[TIMER_FULL\] tail=(\d{1,20}) kept=(\d{1,20}) boundary=(\d{1,20}) selected=(\d{1,20}) last=(\d{1,20}) end=(\d{1,20})\r?\n"
    matches=re.findall(fmt,raw,re.M)
    need(len(matches)==raw.count(b"[TIMER_FULL]")==1,"complete timer coverage")
    tail,kept,boundary,used,last,end=fields=tuple(map(int,matches[0]))
    stored=min(slow,2048)
    need(max(fields)<2**64 and len(rows)==min(64,slow) and
         tail==slow-stored and kept==min(64,tail) and
         stored<=boundary<=last<=count and tail<=last-boundary and
         (tail>0 or last==boundary) and (slow==0)==(last==0)==(end==0) and
         used==sum(row[1]>boundary for row in rows) and used<=kept and
         all(row[1]<=last and row[5]<=end and (row[1]==last)==(row[5]==end) for row in rows)
         and (not rows or slow>64 or rows[-1][1]==last),
         "inconsistent timer coverage")
    return fields


def full_timer_controls():
    def tag(values):
        return (b"[TIMER_FULL] tail=%d kept=%d boundary=%d selected=%d last=%d end=%d\r\n"%tuple(values))
    good=tag([80,64,3000,3,3149,3500])
    data=[(i,100+i,0,0,0,200+i,0)for i in range(61)]
    data.extend([(i,i+3000,0,0,0,i+3250,1)for i in range(61,64)])
    need(full_timer(good,4000,2128,data)==(80,64,3000,3,3149,3500),"timer overflow")
    full_timer(tag([0,0,0,0,0,0]),1001,0,[])
    full_timer(tag([0,0,100,0,100,200]),1001,1,data[:1])
    full_timer(tag([0,0,3000,0,3000,4000]),4000,2048,[(i,i+1,0,0,0,i+8,0)for i in range(64)])
    bad=[b"",good+good,b"x"+good,good[:-2],good.replace(b"tail=80",b"tail=+80")]
    for key,value in [(0,81),(1,63),(2,2047),(2,3061),(3,1),(3,65),(4,4001),
                      (4,3060),(4,3063),(5,3313),(5,0),(5,2**64)]:
        fields=[80,64,3000,3,3149,3500]
        fields[key]=value
        bad.append(tag(fields))
    for raw in bad:
        try:
            full_timer(raw,4000,2128,data)
        except RuntimeError:
            continue
        raise AssertionError("inconsistent full timer coverage accepted")
    print("FULL_TIMER_CONTROLS accepted=4 refused=%d"%len(bad),flush=True)


def timer_samples(raw,hz):
    totals=re.findall(rb"\[TIMER\] count=(\d+) slow=(\d+) invalid=0 off=true\r?\n",raw)
    entries=re.findall(rb"\[TIMER\] (\d+) (\d+) (\d+) (\d+) (\d+) (\d+) ([01])\r?\n",raw)
    need(len(totals)==1 and len(entries)+1==raw.count(b"[TIMER]") and
         10**8<=hz<=10**10,"timer proof")
    count,slow=map(int,totals[0])
    need(1000<count<2**64 and slow<=count and len(entries)==min(64,slow),"timer count")
    found=[]
    seq=at=0
    for row in entries:
        i,n,old,enter,eoi,done,mode=sample=tuple(map(int,row))
        need(i==len(found) and seq<n<=count and old>0 and
             at<=old<=enter<=eoi<=done<2**64 and (done-old)*2000>=hz,
             "timer row")
        found.append(sample)
        seq,at=n,done
    return count,slow,found


def timer_controls():
    def make(n):
        return (b"[TIMER] count=48000 slow=%d invalid=0 off=true\r\n"%n+
                b"".join(b"[TIMER] %d %d %d %d %d %d %d\r\n"%
                    (i,i+1,1+i*60000,2+i*60000,3+i*60000,50001+i*60000,i%2)
                    for i in range(min(n,64))))
    for n in (0,1,64,65):
        total,slow,rows=timer_samples(make(n),10**8)
        need((total,slow,len(rows))==(48000,n,min(64,n)),"valid timer fixture")
    good=make(2)
    bad=[good+good,good[:-1],good.replace(b"invalid=0",b"invalid=1"),
         good.replace(b"off=true",b"off=false"),good.replace(b"slow=2",b"slow=1"),
         good.replace(b"50001 ",b"50000 "),good.replace(b" 2 3 50001",b" 3 2 50001"),
         good.replace(b"1 2 60001",b"1 1 60001"),good.replace(b"60001 ",b"50000 "),
         good.replace(b"50001 0",b"50001 2"),good.replace(b"48000",b"1000"),
         good.replace(b"1 2 60001",b"2 2 60001"),make(65)+make(1).split(b"\n",1)[1]]
    for item in bad:
        try:
            timer_samples(item,10**8)
        except RuntimeError:
            continue
        raise RuntimeError("accepted malformed timer trace")
    print("PHASE_CONTROLS valid=4 refused=%d"%len(bad),flush=True)


def supervisor_stats(raw,waits,width=8,limit=256):
    m=re.findall(rb"^\[ONBOARD\] bsp_tick groups=([1-9]\d{0,15}) samples=([1-9]\d{0,15}) changes=(0|[1-9]\d{0,15})\r?$",raw,re.M)
    need(raw.count(b"[ONBOARD] bsp_tick ")==len(m)==1,"bad BSP receipt")
    g,n,c=map(int,m[0])
    need(0<waits<=g<=waits*limit and 0<=c<=waits and
         width*g-(width-1)*c<=n<=width*g,"BSP counts")
    return g,n,c,waits+g-c


def queue_record(raw,capped):
    stamp=b"[ONBOARD] idle_queue "
    pattern=rb"^\[ONBOARD\] idle_queue ("+rb" ".join([rb"(?:0|[1-9][0-9]{0,19})"]*8)+rb")\r?$"
    rows=re.findall(pattern,raw,re.M)
    need(len(rows)==raw.count(stamp)==1,"one queue record")
    c,b,r,g,elapsed,guard,tick,limit=map(int,rows[0].split())
    n=elapsed+guard+tick+limit
    need(type(capped) is int and n==capped and 0<=n<2**64 and
         max(c,b,r,g)<2**64 and c==b+elapsed and n<=c<=7*n and
         7*limit+guard+tick<=b and
         0<=64*b-g<=63*(guard+tick) and
         0<=32*g-r-32*guard<=31*tick,"queue accounting")
    return c,b,r,g,elapsed,guard,tick,limit


def queue_controls():
    def sample(*values):
        return b"[ONBOARD] idle_queue "+b" ".join(str(v).encode() for v in values)+b"\n"
    positives=[(0,0,0,0,0,0,0,0),(1,0,0,0,1,0,0,0),(1,1,0,1,0,1,0,0),
               (1,1,1,1,0,0,1,0),(7,7,14336,448,0,0,0,1),(10,9,14337,450,1,1,1,1)]
    for row in positives:
        need(queue_record(sample(*row),sum(row[4:]))==row,"queue fixture")
    good=sample(*positives[4])
    bad=[b"",good+good,good+b"[ONBOARD] idle_queue x",good.replace(b" 7 ",b" 07 "),
         good.replace(b" 7 ",b" -1 "),good.replace(b" 7 ",b" 7.0 "),good.rstrip()+b" 1",
         sample(1,1,32,1,0,0,0,1),sample(1,1,0,1,0,0,1,0),sample(1,1,1,1,0,1,0,0),
         sample(7,7,14336,449,0,0,0,1),sample(7,7,14336,448,0,0,0,0),
         sample(8,8,16384,512,0,0,0,1),sample(1,1,1,1,1,0,0,0),
         sample(3,3,32,1,0,0,1,0),sample(7,7,14335,448,0,0,0,1)]
    for line in bad:
        try:queue_record(line,1)
        except RuntimeError:continue
        raise AssertionError("invalid idle queue record")
    need(len(bad)==16,"queue fixtures")
    print("QUEUE_CONTROLS valid=6 denied=16",flush=True)


def parse_idle_trace(raw,arm,hz,waits):
    # Each group encodes four consecutive 64-bit words, lowest bit first
    # within each word. The fixed-size last group has 224 zero pad bits.
    tail=re.findall(rb"^\[ONBOARD\] idle_span ([1-9][0-9]{0,19}) ([1-9][0-9]{0,10}) ([1-9][0-9]{0,4})\r?$",raw,re.M)
    rows=re.findall(rb"^\[ONBOARD\] idle_bits (0|[1-9][0-9]?) ([0-9a-f]{64})\r?$",raw,re.M)
    need(len(tail)==raw.count(b"[ONBOARD] idle_span ")==1 and
         len(rows)==raw.count(b"[ONBOARD] idle_bits ")==79 and
         raw.rindex(b"[ONBOARD] idle_bits ")<raw.index(b"[ONBOARD] idle_span "),"idle capture length or order")
    start,rate,hits=map(int,tail[0])
    need(start==arm and rate==hz and hits<=min(waits,20000),"idle capture origin")
    data=bytearray()
    for i,(ordinal,line) in enumerate(rows):
        need(int(ordinal)==i,"idle capture ordinal")
        for j in range(0,64,16):
            data.extend(int(line[j:j+16],16).to_bytes(8,"little"))
    need(len(data)==2528 and not any(data[2500:]) and sum(bin(x).count("1") for x in data)==hits,
         "idle capture padding or population")
    return bytes(data[:2500])

def idle_trace_controls():
    arm=34567891
    hz=2_596_284_881
    vals=[0]*316
    vals[0]=1|(1<<63)
    vals[1]=1
    vals[312]=1<<31
    def fixture(words,tot):
        rows=["[ONBOARD] idle_bits %d %s\r\n"%(i,''.join('%016x'%w for w in words[i*4:i*4+4])) for i in range(79)]
        return (''.join(rows)+"[ONBOARD] idle_span %d %d %d\r\n"%(arm,hz,tot)).encode()
    raw=fixture(vals,4)
    read=lambda b:parse_idle_trace(b,arm,hz,20000)
    sample=read(raw)
    need(len(sample)==2500 and [i for i in range(20000) if sample[i//8]&(1<<(i%8))]==[0,63,64,19999] and
         read(fixture([(1<<64)-1]*312+[(1<<32)-1,0,0,0],20000))==bytes([255])*2500,"idle wire reference")
    rows=raw.splitlines(keepends=True)
    bad=[b'',raw+raw,raw+rows[-1],raw[:-6],b''.join(rows[1:]),rows[0]+raw,
         b''.join(rows[1:2]+rows[:1]+rows[2:]),b''.join(rows[-1:]+rows[:-1]),
         raw.replace(b"bits 0 ",b"bits 00 "),raw.replace(b"bits 78 ",b"bits 79 "),
         raw.replace(b"bits 1 ",b"bits 0 "),raw.replace(b"bits 0 8",b"bits 0 x"),
         raw.replace(str(arm).encode()+b" ",b"1 "),raw.replace(str(hz).encode(),b"2"),
         fixture(vals,5),fixture([0]*316,0),fixture(vals[:312]+[1<<32,0,0,0],4),
         fixture(vals[:315]+[8],5)]
    for row in bad:
        try:read(row)
        except RuntimeError:continue
        raise AssertionError("bad idle capture accepted")
    need(len(bad)==18,"idle trace fixture count")
    print("IDLE_CONTROLS valid=2 denied=18",flush=True)
    queue_controls()

def desktop_window(raw,waits,hz,width=32):
    need(width in (32,256),"desktop read width")
    groups=2048//width
    g,n,c,reads=supervisor_stats(raw,waits,width,groups)
    stops=re.findall(rb"^\[ONBOARD\] bsp_stop expired=(\d{1,15}) capped=(\d{1,15}) long=(\d{1,15}) peak=(\d{1,20})\r?$",raw,re.M)
    need(raw.count(b"[ONBOARD] bsp_stop ")==len(stops)==1,"BSP stop receipt")
    expired,cap,slow,peak=map(int,stops[0])
    budget=hz//50000
    need(100000000<=hz<=10000000000 and expired+cap+c==waits and
         waits+(groups-1)*cap<=g and slow<=expired and peak<2**64 and
         (peak>=budget)==bool(expired) and (peak>=50*budget)==bool(slow),
         "BSP stop accounting")
    return (g,n,c,reads),(expired,cap,slow,peak)


def desktop_controls():
    def receipt(g,n,c,x,y,z,p):
        return ("[ONBOARD] bsp_tick groups=%d samples=%d changes=%d\r\n"
                "[ONBOARD] bsp_stop expired=%d capped=%d long=%d peak=%d\r\n"%(g,n,c,x,y,z,p)).encode()
    def validate(row):return desktop_window(row,10,2500000000)
    good=receipt(130,4098,2,7,1,0,50000)
    need(validate(good)==((130,4098,2,138),(7,1,0,50000)) and
         validate(receipt(640,20480,0,0,10,0,49999))==((640,20480,0,650),(0,10,0,49999)) and
         validate(receipt(10,10,10,0,0,0,0))==((10,10,10,10),(0,0,0,0)) and
         validate(receipt(100,3200,0,10,0,1,2500000))==((100,3200,0,110),(10,0,1,2500000)),
         "BSP window reference")
    bad=(b"",good+good,good.splitlines(keepends=True)[0],good+b"[ONBOARD] bsp_stop ",
         receipt(130,4097,2,7,1,0,50000),receipt(130,4161,2,7,1,0,50000),
         receipt(641,20512,0,10,0,0,50000),receipt(72,2304,0,9,1,0,50000),
         receipt(130,4098,2,6,1,0,50000),receipt(130,4098,2,8,1,0,50000),
         receipt(130,4098,2,7,1,0,49999),receipt(130,4098,2,7,1,0,2500000),
         receipt(130,4098,2,7,1,8,2500000),receipt(130,4098,2,7,1,1,2499999),
         receipt(130,4098,2,7,1,1,2**64),receipt(640,20480,0,0,10,0,50000))
    for row in bad:
        try:validate(row)
        except RuntimeError:continue
        raise AssertionError("invalid BSP window")
    need(len(bad)==16,"BSP window cases")
    print("WINDOW_CONTROLS valid=4 denied=16",flush=True)
    def newcheck(row):
        return desktop_window(row,10,2500000000,256)
    base=receipt(17,3842,2,7,1,0,50000)
    need(newcheck(base)==((17,3842,2,25),(7,1,0,50000)) and
         newcheck(receipt(80,20480,0,0,10,0,49999))==((80,20480,0,90),(0,10,0,49999)) and
         newcheck(receipt(10,10,10,0,0,0,0))==((10,10,10,10),(0,0,0,0)) and
         newcheck(receipt(20,5120,0,10,0,1,2500000))==((20,5120,0,30),(10,0,1,2500000)),
         "eight group references")
    invalid=(b"",base+base,base.splitlines(keepends=True)[0],base+b"[ONBOARD] bsp_stop ",
             receipt(17,3841,2,7,1,0,50000),receipt(17,4353,2,7,1,0,50000),
             receipt(81,20736,0,10,0,0,50000),receipt(16,4096,0,9,1,0,50000),
             receipt(17,3842,2,6,1,0,50000),receipt(17,3842,2,8,1,0,50000),
             receipt(17,3842,2,7,1,0,49999),receipt(17,3842,2,7,1,0,2500000),
             receipt(17,3842,2,7,1,8,2500000),receipt(17,3842,2,7,1,1,2499999),
             receipt(17,3842,2,7,1,1,2**64),receipt(80,20480,0,0,10,0,50000))
    for row in invalid:
        try:newcheck(row)
        except RuntimeError:continue
        raise AssertionError("invalid eight group receipt")
    need(len(invalid)==16,"invalid coast count")
    print("COAST_CONTROLS valid=4 denied=16 width=256 groups=8",flush=True)
    idle_trace_controls()


def supervisor_controls():
    def record(g,n,c):
        return ("[ONBOARD] bsp_tick groups=%d samples=%d changes=%d\r\n"%(g,n,c)).encode()
    row=record(400,3200,0)
    need(supervisor_stats(row,100)==(400,3200,0,500) and
         supervisor_stats(record(100,100,100),100)==(100,100,100,100) and
         supervisor_stats(record(25600,204800,100),100)==(25600,204800,100,25600),
         "BSP control")
    rejected=0
    for change in (b"",row+row,b"x"+row,row[:-2]+b" ",record(99,792,0),record(25601,204808,0),
                   record(400,3201,0),record(400,3199,0),record(400,3192,1),record(400,3200,101),
                   record(400,3200,-1),record(400,3200,10**16)):
        try: supervisor_stats(change,100)
        except RuntimeError: rejected+=1
        else: raise AssertionError("invalid BSP stats")
    need(rejected==12,"BSP control count")
    print("BSP_CONTROLS valid=3 denied=12",flush=True)


def worker_costs(raw, loaded):
    # The loader and the capture snapshots share the kernel clock.
    # Each capture is floored to whole milliseconds by the kernel.
    pattern=rb"^\[ONBOARD\] load_ns=([012]) \[(\d{1,20}(?:, \d{1,20}){12})\]\r?$"
    rows=re.findall(pattern,raw,re.M)
    need(raw.count(b"[ONBOARD] load_ns=")==len(rows)==3 and
         [i for i,_ in rows]==[b"0",b"1",b"2"], "incomplete load costs")
    result=[]
    prev=0
    for (_,row),end in zip(rows,loaded):
        values=list(map(int,row.split(b", ")))
        need(len(values)==13 and 0<sum(values)<(end-prev+1)*1_000_000
             and 0<=prev<=end<3000,"load elapsed outside group")
        result.append(values)
        prev=end
    need(len(result)==len(loaded)==3, "load count")
    return result


def worker_cost_controls():
    def enc(i,values):
        return ("[ONBOARD] load_ns="+str(i)+" "+str(values)+"\r\n").encode()
    rows=[enc(i,[1]*13) for i in range(3)]
    sample=b"".join(rows)
    good=[0,1,2999]
    need(worker_costs(sample,good)==[[1]*13]*3,"load parser")
    # 1 ms is outside a first floor of 0, but 999,999 ns still fits.
    prefix=enc(0,[999_999]+[0]*12)
    rest=rows[1]+rows[2]
    need(worker_costs(prefix+rest,good)[0][0]==999_999,"load upper boundary")
    faults=[(sample,[]),(sample,[1,0,2]),(sample,[0,1,3000]),
            (sample,[0,1,2,3]),(sample+rows[1],good),(rest,good),
            (sample[::-1],good),(rows[1]+rows[0]+rows[2],good),(b"X"+sample,good)]
    for numbers in ([0]*13, [1]*12, [1]*14, [-1]*13,
                    [1_000_000]+[0]*12, [1<<64]+[1]*12):
        faults.append((enc(0,numbers)+rest,good))
    for raw,loaded in faults:
        try:
            worker_costs(raw,loaded)
        except RuntimeError:
            continue
        raise AssertionError("bad load accepted")
    print("LOAD_CONTROLS valid=2 refused=%d"%len(faults),flush=True)


def work_counts(raw,snapshot):
    rows=re.findall(rb"^\[SERVO\] hint_work="+rb"(\d{1,20})"+rb" (\d{1,20})"*5+rb"\r?$",raw,re.M)
    need(raw.count(b"[SERVO] hint_work=")==len(rows)==1,"hint totals")
    a,b,c,d,e,f=fields=tuple(map(int,rows[0]))
    hints,extra=snapshot
    need(0<a<=c<=b<=128*a and b<=16*c and 0<d<=f<=e<=128*d and e<=4*f and
         max(fields)<2**64 and a+d>=hints and b+e-a-d>=extra,
         "invalid hint counts")
    return fields


def hint_controls():
    def encoded(row):
        return b"[SERVO] hint_work="+b" ".join(str(x).encode() for x in row)+b"\r\n"
    good=encoded([2,32,2,1,4,1])
    need(work_counts(good,(3,33))==(2,32,2,1,4,1),"positive hint sample")
    test=[(good,(4,33)),(good,(3,34)),(b"",(1,1)),(good*2,(1,1)),(b"x"+good,(1,1))]
    for row in [[2,32,1,1,4,1],[2,33,2,1,4,1],[2,32,2,1,5,1],[2,32,2,0,0,0],
                [2,32,33,1,4,1],[1,129,10,1,4,1],[2,32,2,1,4,5],[0,0,0,1,4,1],
                [1,16,1,1,129,33],[2,32,2,2,4,1],[2**64,2**64,2**64,1,4,1]]:
        test.append((encoded(row),(0,0)))
    for raw,snapshot in test:
        try:
            work_counts(raw,snapshot)
        except RuntimeError:
            continue
        raise AssertionError("invalid hint receipt")
    print("HINT_CONTROLS valid=1 refused=%d"%len(test),flush=True)


def exit_receipts(raw,intervals):
    stamped=[line for line in raw.splitlines() if line.startswith((b"[TIMER] ",b"[TIMER_EXIT] "))]
    need(len(stamped)==1+2*len(intervals) and stamped[0].startswith(b"[TIMER] count=")
         and raw.count(b"[TIMER_EXIT]")==len(intervals),"timer return count")
    prior=[]
    for index,row in enumerate(intervals):
        tag=stamped[1+2*index]
        need(tag==b"[TIMER] "+b" ".join(str(x).encode("ascii") for x in row),"timer order")
        m=re.fullmatch(rb"\[TIMER_EXIT\] (\d{1,2}) (\d{1,20}) (\d{1,20}) (\d{1,20})",stamped[2+2*index])
        need(m is not None,"timer return format")
        slot,num,origin,at=map(int,m.groups())
        need((slot,num,origin)==row[:3] and (not at or (num>1 and origin<=at<=row[3])),
             "unpaired timer return")
        prior.append(at)
    return prior


def exit_controls():
    raw=(b"[TIMER] count=45000 slow=2 invalid=0 off=true\r\n"
         b"[TIMER] 0 1 10 10 11 600 1\r\n[TIMER_EXIT] 0 1 10 0\r\n"
         b"[TIMER] 1 9 700 1250 1251 1252 0\r\n[TIMER_EXIT] 1 9 700 715\r\n")
    spans=[(0,1,10,10,11,600,1),(1,9,700,1250,1251,1252,0)]
    for n in (0,700,715,1250):
        need(exit_receipts(raw.replace(b"715",str(n).encode("ascii")),spans)==[0,n],"timer tail accepted")
    endings=[b"0 9 700 715",b"1 8 700 715",b"1 9 701 715",b"1 9 700 699",b"1 9 700 1251",
             b"1 9 700 715 ",b"1 9 700 -1",b"1 9 700 999999999999999999999"]
    invalid=[raw.replace(b"1 9 700 715",tag) for tag in endings]+[
        raw.replace(b"0 1 10 0",b"0 1 10 10"),raw+raw,raw.split(b"[TIMER_EXIT] 1")[0],
        raw.replace(b"1 9 700 1250",b"1 9 701 1250"),b"\n".join(reversed(raw.splitlines())),
        raw+b"prefix[TIMER_EXIT] 1 9 700 715"]
    for candidate in invalid:
        try:
            exit_receipts(candidate,spans)
        except RuntimeError:
            continue
        raise RuntimeError("bad previous interrupt pairing")
    print("TAIL_CONTROLS valid=4 refused=%d"%len(invalid),flush=True)


def pit_record(raw, long_clock=False):
    tags=(b"[SERVO] ref ",b"[SERVO] median ",b"[APIC] timer:",b"[ONBOARD] sched ")
    rows=[s for s in raw.splitlines() if s.startswith(tags)]
    need([raw.count(t) for t in tags]==[3,1,1,1] and len(rows)==6,"clock record counts")
    def fields(pattern,line):
        m=re.fullmatch(pattern,line)
        need(m is not None,"clock record fields")
        return tuple(map(int,m.groups()))
    pairs=[]
    for idx in range(3):
        i,e,t,b,h,n=fields(rb"\[SERVO\] ref i=(\d) ticks=47727 elapsed=(\d{1,10}) cycles=(\d{1,20}) "
                           rb"bus=(\d{1,12}) tsc=(\d{1,12}) polls=(\d{1,6})",rows[idx])
        need(i==idx and 0<e<0xffffff00 and 0<t*1193182<2**64 and 1<=n<=200000
             and 1000<=b<=10**11 and 10**6<=h<=10**11
             and (b,h)==(e*1193182//47727,t*1193182//47727),"clock counter derivation")
        for x,y in pairs:
            for a,z in [(x,b),(y,h),(x*h,b*y)]:
                need(200*abs(a-z)<=min(a,z),"unstable paired clocks")
        pairs.append((b,h))
    i,b,h,ob,oh=fields(rb"\[SERVO\] median i=(\d) bus=(\d{1,12}) tsc=(\d{1,12}) "
                       rb"prior_bus=(\d{1,20}) prior_tsc=(\d{1,20})",rows[3])
    need(i==sorted(range(3),key=lambda j:pairs[j][1])[1] and (b,h)==pairs[i]
         and 1000<=ob<2**64 and 10**6<=oh<2**64,"paired median")
    bus,tsc=fields(rb"\[APIC\] timer: mode=(?:periodic|tsc-deadline) period=200us "
                   rb"bus_hz=(\d{1,12}) tsc_hz=(\d{1,12}) tsc_deadline_cpu=(?:true|false)",rows[4])
    sched,=fields(rb"\[ONBOARD\] sched hz=(\d{1,12}) samples=\d{1,20} slow=\d{1,20}",rows[5])
    rate=h
    if long_clock:
        rate=long_receipt(raw,h)[-1]
    else:
        need(b"[RATE]" not in raw,"unexpected long-clock evidence")
    need((bus,tsc)==(b,rate) and rate==sched,"programmed median")
    return i,b,h,ob,oh


def long_intersection(points, prior):
    """Rebuild the counter and intersect integer bounds before using its rate."""
    need(len(points)==257 and 100000000<=prior<=10000000000,"long-clock profile")
    total=0
    origins=[]
    low=[]
    high=[]
    last=None
    for i,(index,a,b,c) in enumerate(points):
        need(i==index and 0<a<b<2**64 and b-a<=prior//1000 and 0<=c<=65535,
             "long-clock bracket")
        if last is not None:
            prev,after,old_count,_=last
            need(a-after>=prior*32//1000 and b-prev<=prior*48//1000,"long-clock gap")
            advance=(old_count-c)%65536
            need(advance>=2 and (a-after)*1193182*200<=(advance+1)*prior*201
                 and (b-prev)*1193182*200>=(advance-1)*prior*199,"long-clock step")
            total+=advance
            for x,y,_,t in origins+[last]:
                elapsed=total-t
                low.append((a-y)*1193182//(elapsed+1))
                high.append(-(-(b-x)*1193182//(elapsed-1)))
        last=(a,b,c,total)
        if i<16:
            origins.append(last)
    lo,hi=max(low),min(high)
    need(8*1193182<=total<=11*1193182 and prior*199<=lo*200<=hi*200<=prior*201
         and (hi-lo)*2000000<=lo,"incompatible long-clock intervals")
    return total,prior,lo,hi,(lo+hi)//2


def long_receipt(raw, prior):
    rows=[line for line in raw.splitlines() if line.startswith(b"[RATE]")]
    need(raw.count(b"[RATE]")==len(rows)==258 and
         raw.index(b"[SERVO] median ")<raw.index(b"[RATE]") and
         raw.rindex(b"[RATE]")<raw.index(b"[APIC] timer:"),"long-clock sequence")
    points=[]
    for row in rows[:-1]:
        match=re.fullmatch(rb"\[RATE\] i=(\d{1,3}) pre=(\d{1,20}) post=(\d{1,20}) count=(\d{1,5})",row)
        need(match is not None,"long-clock sample format")
        points.append(tuple(map(int,match.groups())))
    result=long_intersection(points,prior)
    need(rows[-1]==b"[RATE] ticks=%d prior=%d lo=%d hi=%d hz=%d"%result,
         "long-clock publication")
    return result


def long_clock_controls(make):
    old=make([(40000000,80000000)]*3)
    h=pit_record(old)[2]
    exact=2000000000
    def fixture(a):
        return [(i,1+i*66000000,51+i*66000000,(a-i*33*1193182//1000)%65536) for i in range(257)]
    def sample(p):
        return b"[RATE] i=%d pre=%d post=%d count=%d"%p
    def wrap(points,hz):
        result=long_intersection(points,h)
        need(result[2]<=exact<=result[3] and result[4]!=h,"known frequency")
        summary=b"[RATE] ticks=%d prior=%d lo=%d hi=%d hz=%d"%result
        raw=b"\r\n".join([*(sample(p) for p in points),summary,b""])
        programmed=result[4] if hz is None else hz
        return old.replace(b"[APIC]",raw+b"[APIC]").replace(b"tsc_hz=%d"%h,b"tsc_hz=%d"%programmed).replace(
            b"sched hz=%d"%h,b"sched hz=%d"%programmed)
    for phase in [0,1,32768,65535]:
        valid=wrap(fixture(phase),None)
        need(pit_record(valid,True)==pit_record(old),"paired long calibration")
    points=fixture(65535)
    def replace(i,p):
        return valid.replace(sample(points[i])+b"\r\n",sample(p)+b"\r\n")
    _,a,b,c=points[128]
    rows=valid.splitlines(keepends=True)
    bad=[old,wrap(points,h),valid.replace(b"[RATE] ticks=",b"[RATE] ticks=1"),
         valid.replace(b"[RATE] i=",b"[RATE] k=",1),
         valid.replace(b"[RATE] i=1 ",b"[RATE] i=0 "),
         valid.replace(b" prior=",b" prior=1"),
         valid.replace(b" lo=",b" lo=1"),valid.replace(b" hi=",b" hi=1"),
         valid.replace(b"sched hz=",b"sched hz=1"),valid.replace(b"tsc_hz=",b"tsc_hz=1"),
         valid.replace(rows[8],b""),valid+rows[8],valid.replace(rows[8],rows[9]),
         valid.replace(rows[8],b"")+rows[8],
         replace(128,(128,a,b,65536)),replace(128,(128,a,a,c)),
         replace(128,(128,a,b,c+8)),replace(128,(128,a,b,(c+3000)%65536)),
         replace(128,(128,a,b,points[127][3])),replace(128,(128,a+40000000,b+40000000,c)),
         replace(128,(128,2**64,2**64+50,c)),replace(128,(128,a,b+3000000,c))]
    for row,extended in [(valid,False)]+[(x,True) for x in bad]:
        try:
            pit_record(row,extended)
        except RuntimeError:
            continue
        raise RuntimeError("accepted invalid long-clock receipt")
    print("LONG_CONTROLS valid=4 refused=%d"%(len(bad)+1),flush=True)


def pit_bounds(raw, measured=False, long_clock=False):
    # First validate the complete deployed timer and scheduler transcript.
    chosen=pit_record(raw,long_clock)
    tags=(b"[SERVO] edges ",b"[SERVO] raw_median ",b"[SERVO] ref ")
    rows=[s for s in raw.splitlines() if s.startswith(tags)]
    need([raw.count(t) for t in tags]==[3,1,3] and len(rows)==7,"edge record counts")
    outer=[]
    spans=[]
    mids=[]
    if measured:
        stamps,edge_choice=phase_rows(raw)
    for idx in range(3):
        m=re.fullmatch(rb"\[SERVO\] edges i=(\d) total=(\d{1,20}) pre=(\d{1,20}) post=(\d{1,20}) "
                       rb"low=(\d{1,20}) high=(\d{1,20}) bus=(\d{1,12}) hz=(\d{1,12})",rows[idx])
        need(m is not None,"clock edge fields")
        i,total,a,b,c,d,bus,hz=map(int,m.groups())
        t=re.search(rb" cycles=(\d+) bus=(\d+) tsc=(\d+) polls=(\d+)$",rows[4+idx])
        need(t is not None and i==idx and a<b<c<d<=total and total*1193182<2**64,"edge order")
        cycles,freq,selected,polls=map(int,t.groups())
        shortest,longest=c-b,d-a
        need(polls>=2 and (total-shortest)*200<=shortest and
             bus==freq and
             hz==total*1193182//47727 and 10**6<=selected<=hz<=10**11,"edge calculation")
        mid=(shortest+longest)//2
        midhz=mid*1193182//47727
        if measured:
            check_fit(stamps[idx],shortest,longest,cycles)
            need(10**6<=midhz<=hz,"edge midpoint rate")
            for x,y in mids:
                need(all(200*abs(p-q)<=min(p,q)
                         for p,q in [(x,bus),(y,midhz),(x*midhz,bus*y)]),"unstable midpoint pair")
            mids.append((bus,midhz))
        else:
            need(cycles==mid,"legacy midpoint")
        for x,y in outer:
            need(all(200*abs(p-q)<=min(p,q)
                     for p,q in [(x,bus),(y,hz),(x*hz,bus*y)]),"unstable outer pair")
        outer.append((bus,hz))
        spans.append((shortest,longest,total-cycles))
    i=sorted(range(3),key=lambda k:outer[k][1])[1]
    need(rows[3]==b"[SERVO] raw_median i=%d hz=%d"%(i,outer[i][1]),"wrong raw median")
    if measured:
        j=sorted(range(3),key=lambda k:mids[k][1])[1]
        need(edge_choice==(j,mids[j][1]),"edge median selection")
    return i,chosen[0],*spans[chosen[0]]


def pit_bound_controls(make):
    def build(values,drift=(0,0,0)):
        rows=[]
        ref=[]
        for j,(elapsed,middle) in enumerate(values):
            # Edge uncertainty on each side is 28 cycles. Include an
            # independent outer prefix for the raw-median order checks.
            total=middle+140+drift[j]
            hz=total*1193182//47727
            bus=elapsed*1193182//47727
            rows.append(b"[SERVO] edges i=%d total=%d pre=12 post=28 low=%d high=%d bus=%d hz=%d" %
                        (j,total,middle,middle+40,bus,hz))
            ref.append(hz)
        j=sorted(range(3),key=lambda k:ref[k])[1]
        rows.append(b"[SERVO] raw_median i=%d hz=%d"%(j,ref[j]))
        return b"\r\n".join(rows)+b"\r\n"+make(values)
    c=(40000000,80000000)
    x=build([c]*3)
    y=build([c,(40000010,79999995),(39999990,80000002)],(0,120,0))
    need(pit_bounds(x)==(1,1,79999972,80000028,140) and pit_bounds(y)[:2]==(2,0),"edge positives")
    invalid=[x+x,x.split(b"\n",1)[1],x.replace(b"edges i=2",b"edges i=0",1),
             x.replace(b"pre=12",b"pre=28",1),x.replace(b"post=28",b"post=80000000",1),
             x.replace(b"low=80000000",b"low=80000040",1),
             x.replace(b"high=80000040",b"high=80000141",1),
             x.replace(b"low=80000000",b"low=79999996",1),
             x.replace(b"total=80000140",b"total=80000142",1),
             x.replace(b"post=28",b"post=29",1),x.replace(b"bus=",b"bus=1",1),
             x.replace(b"hz=",b"hz=1",1),x.replace(b"polls=123",b"polls=1",1),
             x.replace(b"raw_median i=1",b"raw_median i=2",1),
             build([c]*3,(0,0,400000)),build([c,c,(40000000,80300000)],(0,0,110000))]
    for bad in invalid:
        try:
            pit_bounds(bad)
        except RuntimeError:
            continue
        raise RuntimeError("false edge receipt")
    print("PIT_EDGES_CONTROLS valid=2 refused=%d"%len(invalid),flush=True)


def phase_rows(raw):
    tags=(b"[SERVO] phase ",b"[SERVO] edge_median ",b"[SERVO] edges ",b"[SERVO] raw_median ",
          b"[SERVO] ref ",b"[SERVO] median ",b"[APIC] timer:",b"[ONBOARD] sched ")
    rows=[s for s in raw.splitlines() if s.startswith(tags)]
    order=[0,0,0,1,2,2,2,3,4,4,4,5,6,7]
    need(len(rows)==len(order) and all(s.startswith(tags[k]) for s,k in zip(rows,order)) and
         raw.count(tags[0])==3 and raw.count(tags[1])==1, "phase order")
    stamps=[]
    for i in range(3):
        m=re.fullmatch(rb"\[SERVO\] phase i=(\d) n=64 short=(\d{1,20}) long=(\d{1,20}) ticks=(\d{1,10}) "
                       rb"lo=(\d{1,20}) hi=(\d{1,20}) cycles=(\d{1,20})",rows[i])
        need(m is not None and int(m[1])==i,"count latch fields")
        stamps.append(tuple(map(int,m.groups()[1:])))
    m=re.fullmatch(rb"\[SERVO\] edge_median i=(\d) hz=(\d{1,12})",rows[3])
    need(m is not None,"count median fields")
    return stamps,tuple(map(int,m.groups()))


def check_fit(sample,shortest,longest,cycles):
    a,b,delta,lo,hi,selected=sample
    need(0<a<b<2**64 and b<=64*shortest and 64*30000<=delta<=64*45000,
         "count latch span")
    low=max(shortest,(a*47727)//(delta+64))
    high=min(longest,-(-b*47727//(delta-64)))
    guess=((a+b)*47727+delta)//(2*delta)
    need(0<low==lo<=hi==high and 200*(hi-lo)<=lo and
         selected==cycles==min(hi,max(lo,guess)),"count fit")


def phase_controls(make):
    def build(offset):
        mid=80000000
        hz=lambda n:n*1193182//47727
        cycles=mid+offset
        delta=64*38000
        avg=(cycles*delta)//47727
        rows=[b"[SERVO] phase i=%d n=64 short=%d long=%d ticks=%d lo=%d hi=%d cycles=%d" %
              (i,avg-32,avg+32,delta,mid-28,mid+28,cycles) for i in range(3)]
        rows+=[b"[SERVO] edge_median i=1 hz=%d"%hz(mid)]
        rows+=[b"[SERVO] edges i=%d total=%d pre=12 post=28 low=%d high=%d bus=%d hz=%d" %
               (i,mid+140,mid,mid+40,hz(40000000),hz(mid+140)) for i in range(3)]
        rows+=[b"[SERVO] raw_median i=1 hz=%d"%hz(mid+140)]
        return b"\r\n".join(rows)+b"\r\n"+make([(40000000,cycles)]*3)
    x=build(7)
    for delta in (-28,-9,0,7,28):
        need(pit_bounds(build(delta),True)==(1,1,79999972,80000028,140-delta),
             "valid two-phase record")
    wrong=[x+x,build(29),build(-29),x.split(b"\n",1)[1],x.replace(b"n=64",b"n=63",1),
           x.replace(b"short=",b"short=-",1),x.replace(b"long=",b"long=9",1),
           x.replace(b"ticks=2432000",b"ticks=63",1),x.replace(b"lo=79999972",b"lo=79999973",1),
           x.replace(b"hi=80000028",b"hi=80000027",1),x.replace(b"edge_median i=1",b"edge_median i=0"),
           x.replace(b"edge_median",b"edge_other"),x.replace(b"cycles=80000007",b"cycles=80000008",1),
           x.replace(b"phase i=0",b"phase i=2",1),x.replace(b"short=",b"short=18446744073709551616",1),
           x.replace(b"short=",b"short=0 ",1), x.replace(b"ticks=2432000",b"ticks=2439999",1),
           x.replace(b"edge_median i=1 hz=",b"edge_median i=1 hz=9",1)]
    for bad in wrong:
        need(bad!=x,"unmodified phase control")
        try:
            pit_bounds(bad,True)
        except RuntimeError:
            continue
        raise AssertionError("invalid counter transcript")
    need(len(wrong)==18,"count controls")
    print("PHASE_CONTROLS valid=5 refused=18",flush=True)


def pit_controls():
    def make(steps):
        def hz(n):return n*1193182//47727
        rows=[]
        for i,(e,t) in enumerate(steps):
            rows.append(b"[SERVO] ref i=%d ticks=47727 elapsed=%d cycles=%d bus=%d tsc=%d polls=123" %
                        (i,e,t,hz(e),hz(t)))
        i=sorted(range(3),key=lambda j:steps[j][1])[1]
        b,h=map(hz,steps[i])
        return b"\r\n".join(rows+[
            b"[SERVO] median i=%d bus=%d tsc=%d prior_bus=998000000 prior_tsc=2040000000"%(i,b,h),
            b"[APIC] timer: mode=periodic period=200us bus_hz=%d tsc_hz=%d tsc_deadline_cpu=false"%(b,h),
            b"[ONBOARD] sched hz=%d samples=72 slow=0"%h])+b"\r\n"
    c=(40000000,80000000)
    x=make([c,(40000010,79999995),(39999990,80000002)])
    need(pit_record(x)[0]==0 and pit_record(make([c]*3))[0]==1,"paired positives")
    invalid=[x+x,x.split(b"\n",1)[1],b"\n".join(reversed(x.split(b"\n"))),
             make([c,c,(40000000,81000000)]),make([c,c,(40200000,79610000)]),
             make([c,c,(0,80000000)]),make([c,c,(0xffffff00,80000000)]),
             make([c,c,(40000000,2**64)]),x.replace(b"i=2",b"i=1",1),
             x.replace(b"47727",b"47726",1),x.replace(b"elapsed=4",b"elapsed=5",1),
             x.replace(b"cycles=8",b"cycles=9",1),x.replace(b"polls=123",b"polls=0",1),
             x.replace(b"polls=123",b"polls=200001",1),x.replace(b"median i=0",b"median i=2"),
             x.replace(b"prior_tsc=2040000000",b"prior_tsc=0"),
             x.replace(b"bus_hz=",b"bus_hz=1"),x.replace(b"tsc_hz=",b"tsc_hz=1"),
             x.replace(b"sched hz=",b"sched hz=1"),x.replace(b"200us",b"225us"),
             x.replace(b"periodic",b"off"),x.replace(b"slow=0",b"slow=0x")]
    for row in invalid:
        try:
            pit_record(row)
        except RuntimeError:
            continue
        raise RuntimeError("false clock receipt")
    print("PIT_CONTROLS valid=2 refused=%d"%len(invalid),flush=True)
    phase_controls(make)
    long_clock_controls(make)
    pit_bound_controls(make)


def acknowledged(raw):
    seen=b"[ONBOARD] deferred_ack="
    shifts=b"[ONBOARD] deferred kept="
    marker=b"[ONBOARD] continued="
    bill=b"[ONBOARD] in_place="
    a=re.findall(rb"(?m)^\[ONBOARD\] deferred_ack=(\d{1,20}) observed=(\d{1,20})\r?$",raw)
    b=re.findall(rb"(?m)^\[ONBOARD\] deferred kept=\d{1,20} switched=(\d{1,20})\r?$",raw)
    need(len(a)==len(b)==raw.count(seen)==raw.count(shifts)==raw.count(marker)==raw.count(bill)==1
         and raw.index(shifts)<raw.index(marker)<raw.index(seen)<raw.index(bill),
         "deferred request receipt order")
    ack,observed=map(int,a[0]);switched=int(b[0])
    need(0<=ack<=observed<=switched<2**64,"deferred request accounting")
    return ack,observed,switched


def ack_controls():
    def make(n,v,k):
        return (b"[ONBOARD] deferred kept=1 switched=%d\r\n[ONBOARD] continued=5 min_age=9 max_age=11\r\n"
                b"[ONBOARD] deferred_ack=%d observed=%d\r\n[ONBOARD] in_place=5 charged=250 quantum=50\r\n"%(k,n,v))
    for row in ((0,0,0),(1,1,5),(0,1,2),(2,3,3),(2**64-1,)*3):
        need(acknowledged(make(*row))==row,"deferred positive")
    r=make(1,2,3)
    invalid=[make(-1,1,1),make(2,1,3),make(1,3,2),make(0,0,2**64),make(0,0,10**21),
             r+r,r.split(b"\n",1)[1],b"\n".join(reversed(r.split(b"\n"))),
             r.replace(b"ack=",b"ack=x"),r.replace(b"observed=",b"seen="),
             r.replace(b"deferred_ack=",b"removed="),r.replace(b"continued=",b"replaced="),
             r.replace(b"in_place=",b"invalid="),r.replace(b"observed=2",b"observed=2 "),
             r+b"[ONBOARD] deferred_ack=foo"]
    for x in invalid:
        try:
            acknowledged(x)
        except RuntimeError:
            continue
        raise RuntimeError("false deferred receipt")
    print("ACK_CONTROLS valid=5 refused=%d"%len(invalid),flush=True)


def continued_slice(raw):
    key=b"[ONBOARD] continued="
    activation=b"[ONBOARD] activation_done="
    billing=b"[ONBOARD] in_place="
    hits=re.findall(rb"(?m)^\[ONBOARD\] continued=(\d+) min_age=(\d+) max_age=(\d+)\r?$",raw)
    need(len(hits)==raw.count(key)==raw.count(activation)==raw.count(billing)==1
         and raw.index(activation)<raw.index(key)<raw.index(billing),"single ordered mid-slice receipt")
    n,first,last=map(int,hits[0])
    need((n==0 and first==last==0) or
         (0<n<2**64 and 8<=first<=last<50 and (n>1 or first==last)),"unexpired slice accounting")
    return n,first,last

def continuation_controls():
    def make(n,a,b):
        return (b"[ONBOARD] activation_done=3\r\n[ONBOARD] continued=%d min_age=%d max_age=%d\r\n"
                b"[ONBOARD] in_place=5 charged=250 quantum=50\r\n"%(n,a,b))
    for shape in [(0,0,0),(1,8,8),(1,49,49),(20,8,49)]:
        need(continued_slice(make(*shape))==shape,"mid-slice valid case")
    good=make(10,10,24)
    bad=[make(0,8,8),make(1,8,9),make(1,0,0),make(2,7,10),make(2,49,50),
         make(2,15,14),make(2**64,8,49),good+good,good.split(b"\n",1)[1],
         good.replace(b"continued=",b"removed="),good.replace(b"max_age=24",b"max_age=24x"),
         b"\n".join(good.split(b"\n")[::-1])]
    for data in bad:
        try:
            continued_slice(data)
        except RuntimeError:
            continue
        raise RuntimeError("invalid continuation admitted")
    print("MID_CONTROLS valid=4 refused=%d"%len(bad),flush=True)

def desk_turns(raw, bound, issued):
    prefix=b"[ONBOARD] desk_turns="
    boot=b"[DESKTOP:READY]"
    done=b"[ONBOARD] activation_done="
    rows=re.findall(rb"(?m)^\[ONBOARD\] desk_turns=([1-9]\d{0,19}) ([1-9]\d{0,19})\r?$",raw)
    need(len(rows)==raw.count(prefix)==raw.count(boot)==raw.count(done)==raw.count(CLOSED)==1 and
         raw.index(boot)<raw.index(done)<raw.index(prefix)<raw.index(CLOSED),
         "desktop turn markers")
    a,b=map(int,rows[0])
    need(3_000_000_000<=bound<2**64 and bound-1_000_000_000<=a<b<issued<bound,
         "desktop turn budget")
    return a,b

def desk_controls():
    boot=b"[DESKTOP:READY]\r\n"
    done=b"[ONBOARD] activation_done=6000000004 deferred=true\r\n"
    prefix=b"[ONBOARD] desk_turns="
    row=prefix+b"6000000000 6000000001\r\n"
    end=CLOSED+b"\r\n"
    valid=boot+done+row+end
    def read_turns(raw):
        return desk_turns(raw,7_000_000_000,6_000_000_003)
    need(read_turns(valid)==(6_000_000_000,6_000_000_001),"desktop turn example")
    bad=[boot+done+end,valid+row,valid+prefix,boot+row+done+end,
         done+boot+row+end,boot+done+end+row,done+row+end,boot+valid]
    for malformed in (b"0 6000000001",b"5999999999 6000000001",b"6000000001 6000000000",
                      b"6000000000 6000000000",b"6000000000 6000000003",b"6000000000 7000000000",
                      b"6000000000",b"6000000000 6000000001 2",b"6000000000 06000000001"):
        bad.append(boot+done+prefix+malformed+b"\n"+end)
    for raw in bad:
        try: read_turns(raw)
        except RuntimeError: continue
        raise RuntimeError("bad desktop turn accepted")
    need(len(bad)==17,"desktop turn controls")
    print("DESK_REFUSALS",len(bad),flush=True)

def guest_edges(raw, issued, ready, arm, until):
    rows = re.findall(rb"(?m)^\[SYNC_MARKS\] ((?:\d{1,20} ){5}\d{1,20})\r?$", raw)
    need(len(rows) == raw.count(b"[SYNC_MARKS]") == 1, "guest clock receipt")
    a,b,c,d,e,f = marks = list(map(int, rows[0].split()))
    need(0 < issued <= a <= b <= ready < arm < c <= d < until <= e <= f < 2**64
         and 3_000_000_000 <= c-arm < 5_000_000_000, "guest clock order")
    return marks

def edge_rest(ready, seen, accepted, remaining):
    # The camera check requires an empty stream. No regular input
    # can arrive earlier, and any early data must still fail closed.
    need(all(type(v) is bool for v in (ready,seen,accepted)) and
         type(remaining) is int and 0<remaining<=40_000_000 and
         (not seen or ready) and (not accepted or seen),"stream phase")
    if not ready:
        return 0,remaining
    if accepted:
        return 3,remaining
    return (2 if seen else 1), min(remaining,110_000)


def outer_pause_ns(loading,capturing,now,until):
    # Use the phase after the stream read. In particular a completed
    # header can change the next interval in this very iteration.
    need(type(loading) is bool and type(capturing) is bool and
         type(now) is int and now>=0 and
         (until is None or (type(until) is int and until>0)),"observer phase")
    if loading or capturing:
        return 3_000_000
    if until is not None and now<until:
        return 5_000_000
    return 40_000_000


def outer_pause_controls():
    valid=denied=0
    for load in (False,True):
        for photo in (False,True):
            for now,until,normal in ((0,None,40),(0,11,5),(10,11,5),(11,11,40),(12,11,40)):
                want=3 if load or photo else normal
                need(outer_pause_ns(load,photo,now,until)==want*1_000_000,"observer cadence")
                valid+=1
    for bad in ((0,False,1,2),(False,1,1,2),(False,False,True,2),
                (False,False,-1,2),(False,False,1,True),(False,False,1,0)):
        try: outer_pause_ns(*bad)
        except RuntimeError: denied+=1
        else: raise AssertionError("bad observer cadence accepted")
    need((valid,denied)==(20,6),"cadence coverage")
    print("OUTER_CONTROLS valid=20 denied=6",flush=True)


def edge_rest_controls():
    valid=denied=0
    for limit in (1,109_999,110_000,110_001,3_000_000,40_000_000):
        for step,args in enumerate(((False,False,False),(True,False,False),
                                    (True,True,False),(True,True,True))):
            pause=110_000 if step in (1,2) and limit>110_000 else limit
            need(edge_rest(*args,limit)==(step,pause),"rest boundary")
            valid+=1
    for args in ((False,True,False,1),(False,True,True,1),(False,False,True,1),
                 (True,False,True,1),(True,False,False,True),(True,False,False,0),
                 (1,False,False,1),(True,False,False,40_000_001)):
        try: edge_rest(*args)
        except RuntimeError: denied+=1
        else: raise AssertionError("illegal rest accepted")
    need((valid,denied)==(24,8),"rest control coverage")
    print("EDGE_REST_CONTROLS valid=24 denied=8",flush=True)


# Supplement the normal placement audit with short, timestamped samples
# during existing observer sleeps. Use the same thread and retained files.
# These samples can locate a stall. Kernel counters can lag the event,
# and a runnable task is not necessarily running. Never adjust a deadline.
def wake_text(fd, read=os.pread):
    # Retain the same bound and read through EOF, including after short
    # reads. The initial offset is always zero, even for a retained fd.
    raw = read(fd, 8192, 0)
    if not raw:
        raise RuntimeError("empty wake input")
    more = read(fd, 8192, len(raw))
    while more:
        raw += more
        if len(raw) > 65536:
            raise RuntimeError("wake input size")
        more = read(fd, min(8192, 65537-len(raw)), len(raw))
    if raw[-1] != 10 or b"\x00" in raw:
        raise RuntimeError("truncated wake input")
    return raw.decode()


def wake_state(record, prefix, allowed):
    # Linux places the process name in parentheses. Its last ')' closes
    # the name even if a thread includes separators in its own name.
    if type(record) is not str or not 0 < len(record) < 8192 or not record.startswith(prefix):
        raise RuntimeError("wake stat header")
    _, sep, tail = record.rpartition(") ")
    fields = tail.split(None, 37)
    if not sep or len(fields) < 37 or len(fields[0]) != 1 or fields[0] not in "RSDTtWPI":
        raise RuntimeError("wake stat fields")
    cpu = fields[36]
    if not (1 <= len(cpu) <= 4 and cpu.isascii() and cpu.isdecimal() and int(cpu) in allowed):
        raise RuntimeError("wake cpu")
    if not tail.startswith(fields[0]):
        raise RuntimeError("wake task state")
    return fields[0]


def wake_reader_controls():
    def check(parts, good):
        def fetch(read, absolute):
            i = offset = 0
            def next_part(fd, length, at=None):
                nonlocal i, offset
                assert fd == 83 and (at == offset if absolute else at is None)
                value = parts[i]
                i += 1
                assert 0 <= len(value) <= length <= 8192
                offset += len(value)
                return value
            try:
                if absolute:
                    val = read(83, next_part)
                else:
                    val = read(83, lambda *_: 0, next_part)
            except (RuntimeError, UnicodeDecodeError):
                assert not good
                return None
            assert good and i == len(parts)
            return val
        assert fetch(refreshed, False) == fetch(wake_text, True)

    for chunks in [[b"0 1 2\n", b""], [b"0",b" 1",b" 2\n",b""],
                   [b"u\xc3",b"\xa9\n",b""], [b"z"*8192]*7+[b"x"*8191+b"\n",b""]]:
        check(chunks, True)
    for chunks in [[b""], [b"0 1",b""], [b"x\x00\n",b""],
                   [b"x"*8192]*8+[b"\n"], [b"\xff\n",b""]]:
        check(chunks, False)
    def stat_row(state, cpu):
        return "71 (engine ) ) id) " + " ".join([state]+["5"]*35+[cpu,"9","2"])+"\n"
    for state in "RSDTtWPI":
        for cpu in ("3","0003"):
            line=stat_row(state,cpu)
            assert last_cpu(line,71,{3})==3
            assert wake_state(line,"71 (",{3})==state
    valid=stat_row("S","3")
    for line in [valid.replace("71 (","711 ("),valid.replace("71 (","7 ("),"71 (x) R 3",
                 "71 (x cannot end",stat_row("Z","3"),stat_row("RR","3"),valid+"x"*8192,
                 stat_row("S","2"),stat_row("S","-3"),stat_row("R","00003"),stat_row("P","٣")]:
        for check_one in (lambda: last_cpu(line,71,{3}),lambda: wake_state(line,"71 (",{3})):
            try:
                check_one()
            except RuntimeError:
                continue
            raise RuntimeError("malformed wake stat accepted")
    print("WAKE_READER paired_inputs=9 paired_rows=27 exact_limit=65536",flush=True)


def wake_reader_cost():
    # Paired same-host observations of this test process only. Exercise
    # the real Linux file interfaces before starting the simulation.
    tid=os.getpid()
    prefix=str(tid)+" ("
    cpus=os.sched_getaffinity(0)
    flags=os.O_RDONLY|os.O_NOFOLLOW|os.O_CLOEXEC
    with contextlib.ExitStack() as stack:
        def descriptor(name):
            fd=os.open("/proc/thread-self/"+name,flags)
            stack.callback(os.close,fd)
            need(stat.S_ISREG(os.fstat(fd).st_mode) and not os.get_inheritable(fd),"reader identity")
            return fd
        run=descriptor("schedstat")
        task=descriptor("stat")
        def baseline():
            timers=refreshed(run)
            value=refreshed(task)
            last_cpu(value,tid,cpus)
            return tuple(map(int,timers.split())),value.rsplit(") ",1)[1][0]
        def updated():
            timers=wake_text(run)
            value=wake_text(task)
            return tuple(map(int,timers.split())),wake_state(value,prefix,cpus)
        def bench(fn,count):
            before=time.thread_time_ns()
            last=0
            for _ in range(count):
                stats,state=fn()
                need(len(stats)==3 and stats[0]>=last and state=="R","reader self test")
                last=stats[0]
            return time.thread_time_ns()-before
        bench(baseline,64)
        bench(updated,64)
        rounds=[]
        for i in range(8):
            order=[baseline,updated] if i%2==0 else [updated,baseline]
            both=[bench(fn,512) for fn in order]
            rounds.append(both if i%2==0 else both[::-1])
        need(len(rounds)==8 and all(min(row)>0 for row in rounds),"reader timing")
        print("WAKE_READER_CPU rounds=8 samples=512 ns",json.dumps(rounds,separators=(",",":")),flush=True)


def wait_kind(name):
    # One kernel-supplied token. Export only these coarse categories.
    # 0 unavailable/resumed, 1 futex, 2 timer sleep, 3 ready wait,
    # 4 I/O wait, 5 other known-format wait. Do not identify a mutex.
    if type(name) is not bytes or not re.fullmatch(rb"[A-Za-z_][A-Za-z0-9_]{0,126}",name):
        return 0
    if name.startswith((b"futex_",b"__futex_")) or name==b"do_futex":
        return 1
    if name in (b"hrtimer_nanosleep",b"do_nanosleep",b"schedule_hrtimeout_range_clock"):
        return 2
    if name in (b"do_epoll_wait",b"ep_poll",b"do_poll",b"do_sys_poll",b"poll_schedule_timeout"):
        return 3
    if name in (b"io_schedule",b"io_schedule_timeout",b"folio_wait_bit_common"):
        return 4
    return 5


class WaitChannel:
    def __init__(self, stack, task, key):
        self.rows = []
        self.task, self.key = task, key
        self.path = task/"wchan"
        self.fd = None
        need(os.path.samestat(self.key,task.stat()),"wait task changed")
        try:
            fd = os.open(self.path,os.O_RDONLY|os.O_CLOEXEC|os.O_NOFOLLOW)
        except (FileNotFoundError,PermissionError):
            return
        stack.callback(os.close,fd)
        self.fd = fd
        self.check()

    def check(self):
        need(os.path.samestat(self.key,self.task.stat()),"changed wait task")
        if self.fd is not None:
            md=os.fstat(self.fd)
            need(stat.S_ISREG(md.st_mode) and os.path.samestat(md,self.path.lstat())
                 and not os.get_inheritable(self.fd),"changed wait descriptor")

    def observe(self,index,hi):
        need(0<index<320000 and (not self.rows or self.rows[-1][0]<index)
             and len(self.rows)<8192,"wait sample limit")
        self.check()
        start=time.monotonic_ns()
        try:
            kind=wait_kind(os.pread(self.fd,128,0)) if self.fd is not None else 0
        except (FileNotFoundError,PermissionError):
            kind=0
        stop=time.monotonic_ns()
        self.check()
        need(0<hi<=start<=stop,"wait sample interval")
        self.rows.append([index,start-hi,stop-hi,kind])

    def export(self,wake):
        self.check()
        # Every consecutive pair must be represented, including unknowns.
        s = memoryview(wake.buf)[wake.fmt.size-1:wake.n*wake.fmt.size:wake.fmt.size]
        need(len(s)==wake.n and [v[0] for v in self.rows]==
             [j for j in range(1,wake.n) if s[j-1]==s[j]==ord("S")],"wait coverage")
        blob=json.dumps(self.rows,separators=(",",":")).encode("ascii")
        print("WAIT_CLASS",int(self.fd is not None),len(self.rows),digest(blob),flush=True)
        for off in range(0,len(blob),2700):
            print("WAIT_CHUNK",off,blob[off:off+2700].decode("ascii"),flush=True)


def wait_channel_controls():
    words=[b"0",b"futex_wait_queue",b"__futex_wait",b"hrtimer_nanosleep",
           b"ep_poll",b"io_schedule",b"any_unmapped_symbol",b"",b"A"*128,
           b"futex_bad value",b"futex_wait\n",b"unknown\0",None,42]
    need(list(map(wait_kind,words))==[0,1,1,2,3,4,5,0,0,0,0,0,0,0],"wait classes")
    task=Path("/proc/self/task")/str(os.getpid())
    with contextlib.ExitStack() as stack:
        probe=WaitChannel(stack,task,task.stat())
        probe.observe(1,time.monotonic_ns())
        need(len(probe.rows)==1 and probe.rows[0][3] in range(6),"reader trial")
        for i,stamp in ((0,1),(1,1),(320000,1),(2,2**64)):
            try:
                probe.observe(i,stamp)
            except RuntimeError:
                continue
            raise AssertionError("bad wait marker")
        need(len(probe.rows)==1,"counter rejection")
        if probe.fd is not None:
            need(not os.get_inheritable(probe.fd),"wait descriptor")
    print("WAIT_CONTROLS tokens=14 rejected=4",flush=True)


class WakeTrace:
    fmt = struct.Struct("<QQQQQIB")
    limit = 320000
    period = 200_000

    def __init__(self,files,tid,allowed):
        self.buf = bytearray(self.limit*self.fmt.size)
        self.run_fd = files.fds[(tid,"schedstat")][0]
        self.stat_fd = files.fds[(tid,"stat")][0]
        need(type(tid) is int and tid>0, "wake task identity")
        self.tid = tid
        self.prefix = str(tid) + " ("
        self.allowed = set(allowed)
        self.n = self.cost = self.next = self.size = 0
        self.origin = None

    def append(self,lo,hi,counters,record,size):
        state = wake_state(record,self.prefix,self.allowed)
        need(len(counters)==3 and all(type(x) is int and 0<=x<2**64 for x in counters)
             and 0<lo<=hi<2**64 and lo>=self.next and self.size<=size<2**23
             and self.n<self.limit,"wake sample")
        self.fmt.pack_into(self.buf,self.n*self.fmt.size,lo,hi,*counters,size,ord(state))
        self.n+=1
        self.size=size
        self.next=hi+self.period
        return state

    def wait(self,fd,end):
        # Avoid a burst of stale samples on resumption. Stop observing
        # after the first retired byte, while preserving the outer wait.
        while True:
            stamp=time.monotonic_ns()
            if stamp>=end:
                return
            due=end if self.size>80 else min(end,self.next)
            if stamp<due:
                time.sleep((due-stamp)/1e9)
                continue
            begin=time.thread_time_ns()
            lo=time.monotonic_ns()
            run=wake_text(self.run_fd)
            state=wake_text(self.stat_fd)
            size=os.fstat(fd).st_size
            hi=time.monotonic_ns()
            flag=self.append(lo,hi,tuple(map(int,run.split())),state,size)
            if flag=="S" and self.n>=2 and self.buf[(self.n-1)*self.fmt.size-1]==ord("S"):
                self.channel.observe(self.n-1,hi)
            self.cost+=time.thread_time_ns()-begin

    def export(self):
        need(0<self.n<=self.limit and self.cost>0 and self.origin is not None,
             "missing wake trace")
        raw=bytes(memoryview(self.buf)[:self.n*self.fmt.size])
        buf=base64.b64encode(zlib.compress(raw,6)).decode("ascii")
        self.channel.export(self)
        print("WAKE_FORMAT",self.fmt.size,self.period,self.origin,self.cost)
        print("WAKE_HOST",self.n,digest(raw),len(buf))
        for off in range(0,len(buf),3000):
            print("WAKE_TRACE",off,buf[off:off+3000])


def wake_controls():
    class Fixture:
        fds={(7,"schedstat"):(11,), (7,"stat"):(12,)}
    def sample(cpu="2",state="S"):
        return "7 (probe ) name) "+" ".join([state]+["0"]*35+[cpu])+"\n"
    control=WakeTrace(Fixture(),7,{2})
    def add(lo=900000,hi=900002,run=(3,1,4),info=sample(),size=80):
        control.append(lo,hi,run,info,size)
    add(1,2,(1,0,2),sample(state="R"),56)
    add(200002,200003)
    assert list(control.fmt.iter_unpack(control.buf[:control.fmt.size*2]))==[
        (1,2,1,0,2,56,82),(200002,200003,3,1,4,80,83)]
    invalid=[dict(lo=400002),dict(lo=900003),dict(hi=2**64),dict(run=(1,2)),
             dict(run=(-1,2,3)),dict(run=(1,2,2**64)),dict(size=56),dict(size=2**23),
             dict(info=sample("3")),dict(info=sample(state="Z")),
             dict(info=sample().replace("7 (","71 ("))]
    for change in invalid:
        try:
            add(**change)
        except RuntimeError:
            continue
        raise RuntimeError("bad wake observation accepted")
    need(control.n==2 and control.size==80 and control.next==400003,
         "denied observation changed trace")
    control.n=control.limit
    try:
        add()
    except RuntimeError:
        pass
    else:
        raise RuntimeError("wake overflow")
    print("WAKE_CONTROLS valid=2 refused=12",flush=True)


class ClockEdges:
    # A occupies [0,56), L uses [56,80), the first retired byte is #80.
    # Bracket visibility at the kernel file rather than the buffered reader.
    def __init__(self):
        self.previous = None
        self.events = []
        self.count = 0
        self.rests = [0,0,0,0]

    def add(self, lo, size, hi):
        p = self.previous
        self.count += 1
        need(self.count <= 2_000_000 and 0 < lo <= hi and 0 <= size < 2**20 and
             ((p is None and size == 0) or (p is not None and p[2] <= lo and p[1] <= size)),
             "invalid observer")
        if p is not None:
            for offset in (0,56,80):
                if p[1] <= offset < size:
                    self.events.append((offset,p[0],hi,p[1],size))
        self.previous = (lo,size,hi)

    def sample(self, fd):
        # The retired stream reaches ~8.20 MB. Our sub-MiB observer only
        # needs to witness its first byte. Leave the full bounded archive
        # and all its later validation to check_servo().
        if len(self.events) == 3:
            return
        lo = time.monotonic_ns()
        size = os.fstat(fd).st_size
        self.add(lo,size,time.monotonic_ns())

    def delay(self, fd, seconds, ready, accepted, wake=None):
        # Keep the original outer budget. Ineligible waits have no inner
        # wakeups. Return to the parser on first visibility or a short read.
        end = time.monotonic_ns() + round(seconds*1e9)
        while True:
            left=end-time.monotonic_ns()
            if left<=0:
                break
            phase,ns=edge_rest(ready,bool(self.events),accepted,left)
            self.rests[phase]+=1
            if wake is not None and phase==3:
                wake.wait(fd,end)
            else:
                time.sleep(ns/1e9)
            self.sample(fd)
            need(ready or not self.events,"premature stream")
            if not accepted and self.events:
                break

    def records(self, mark):
        need([e[0] for e in self.events]==[0,56,80] and
             self.events[0][2] <= self.events[1][1] <= self.events[1][2] <= mark <= self.events[2][1],
             "unresolved observer boundaries")
        return [(o,a-mark,b-mark,n,m) for o,a,b,n,m in self.events]

def edge_controls():
    outer_pause_controls()
    edge_rest_controls()
    def make(nums):
        return b"[SYNC_MARKS] " + b" ".join(str(n).encode() for n in nums) + b"\r\n"
    nums=[2,3,4_000_000_000,4_000_000_001,11_000_000_001,11_000_000_002]
    def checked(raw):
        return guest_edges(raw,1,3,4,10_000_000_004)
    good = make(nums)
    need(checked(good)==nums, "valid timing case")
    invalid=[b"",good+good,make(nums[:-1]),good.replace(b" 3 ",b" -3 "),make(nums+[0])]
    for i,v in [(0,0),(0,4),(1,4),(2,20),(2,6_000_000_000),(3,30),
                (3,12_000_000_000),(4,9_000_000_000),(5,5),(5,2**64)]:
        altered=list(nums)
        altered[i]=v
        invalid.append(make(altered))
    for raw in invalid:
        try: checked(raw)
        except RuntimeError: continue
        raise RuntimeError("bad guest timing accepted")
    def observe(data):
        edge = ClockEdges()
        for row in data: edge.add(*row)
        return edge.records(20)
    healthy = [(1,0,2),(3,56,4),(9,56,10),(11,57,12),(17,80,18),(22,80,23),(26,86,27)]
    need(observe(healthy)==[(0,-19,-16,0,56),(56,-11,-8,56,57),(80,2,7,80,86)],
         "edge visibility brackets")
    complete = ClockEdges()
    for row in healthy:
        complete.add(*row)
    saved = (complete.count,complete.previous,complete.records(20))
    complete.sample(-1)  # Would fail on any attempt to read the stream.
    need(saved == (complete.count,complete.previous,complete.records(20)), "observer retirement")
    print("EDGE_RETIRED sealed=3 more_samples=0",flush=True)
    bad = [healthy[1:], healthy[:-1], healthy+[(25,87,28)], healthy+[(29,80,31)],
           healthy+[(29,87,28)],healthy+[(28,2**20,29)],[(1,0,2),(3,83,4)]]
    for rows in bad:
        try: observe(rows)
        except RuntimeError: continue
        raise RuntimeError("bad observer accepted")
    print("EDGE_CONTROLS guest",len(invalid),"host",len(bad),flush=True)


def retired(run):
    raw = (run / "serial.log").read_bytes()
    faults(raw)
    expected = (b"[NV] default=NVDriver v0.4.0 commit=84225abe7d4097cf51fb43c7fbe33441f9d38603 "
                b"preferred=621.73.03 displays=0 candidates=0 inventory=empty fallback=framebuffer+cpu")
    need(raw.count(expected) == 1, "NVDriver software boot identity")
    print("NV_BOOT", expected.decode())
    need(raw.count(b"[NV] state=Missing renderer=framebuffer compute=cpu") == 1, "GPU fallback policy")
    print("NV_BOOT_STATUS state=Missing renderer=framebuffer compute=cpu")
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
    seed=b"[SCANOUT] initialized pages=3 before_control=true"
    note=re.findall(rb"\[ONBOARD\] activation_done=(\d+) deferred=true\r?\n",raw)
    armed=re.findall(rb"\[ONBOARD\] armed=(\d+) ctrl=(\d+) model=(\d+) stop=(\d+)\r?\n",raw)
    need(raw.count(seed)==raw.count(b"[SCANOUT] initialized ")==1 and
         raw.index(seed)<raw.index(b"[SCANOUT] flip=1 page=1")<raw.index(b"[ONBOARD] init=") and
         len(armed)==len(note)==raw.count(b"[ONBOARD] activation_done=")==1,
         "virtual boot pages or retired receipt")
    arm,ctrl,model,until=map(int,armed[0])
    ready=int(note[0])
    need(ctrl!=model and until-arm==60_000_000_000 and arm>20_000_000 and
         arm-20_000_000<=ready<until and raw.count(b"[ONBOARD] reaped lane=")==3 and
         raw.index(b"[ONBOARD] idle ")<raw.rindex(b"[ONBOARD] reaped lane=")<
         raw.index(b"[ONBOARD] armed=")<raw.index(b"[ONBOARD] activation_done=")<
         raw.index(CLOSED),"activation timing or retirement")
    match=re.findall(rb"\[ONBOARD\] loading_deadline=(\d+)\r?\n",raw)
    need(len(match)==raw.count(b"[ONBOARD] loading_deadline=")==1 and
         raw.index(b"[ONBOARD] armed=")<raw.index(b"[ONBOARD] loading_deadline=")<
         raw.index(b"[ONBOARD] activation_done="),"retired readiness evidence")
    bound=int(match[0])
    issued=arm-20_000_000
    need(bound>=3_000_000_000 and 0<bound-issued<=1_000_000_000 and
         issued<=ready<arm,"startup budget")
    print("DESK_TURNS",*desk_turns(raw,bound,issued),flush=True)
    print("BUDGET_CLOCK",bound-3_000_000_000,issued,bound,ready,arm,flush=True)
    print("BOOT_HANDOFF",arm,ready,until,arm-ready,flush=True)
    print("GUEST_EDGES",*guest_edges(raw,issued,ready,arm,until),flush=True)
    billing=re.findall(rb"\[ONBOARD\] in_place=(\d+) charged=(\d+) quantum=(\d+)\r?\n",raw)
    need(len(billing)==raw.count(b"[ONBOARD] in_place=")==1 and
         raw.index(b"[ONBOARD] activation_done=")<raw.index(b"[ONBOARD] in_place=")<
         raw.index(CLOSED),"retired billing")
    print("PIT_BOUNDS",*pit_bounds(raw,True),flush=True)
    print("PIT_RECORD",*pit_record(raw),flush=True)
    print("ACK_RECORD",*acknowledged(raw),flush=True)
    continued,youngest,oldest=continued_slice(raw)
    print("MID_RECORD",continued,youngest,oldest,flush=True)
    need(continued>0,"continuation was not exercised")
    placed,charged,quantum=map(int,billing[0])
    need(quantum==50 and (placed==0)==(charged==0) and
         0<=placed*quantum<=charged<2**64,"in-place accounting")
    print("QUANTUM_RECORD",placed,charged,quantum,flush=True)
    counts = re.findall(rb"\[ONBOARD\] sched hz=(\d+) samples=(\d+) slow=(\d+)", raw)
    events = re.findall(rb"\[ONBOARD\] wait start=(\d+) span=(\d+) owner=(\d+)", raw)
    need(len(counts) == raw.count(b"[ONBOARD] sched ") == 1, "scheduler counters")
    hz, samples, slow = map(int, counts[0])
    need(hz >= 1000 and samples > 0 and slow <= samples and
         len(events) == raw.count(b"[ONBOARD] wait ") == min(16, slow) and
         all(int(start) > 0 and int(span) >= hz // 1000 and int(owner) in (0, 1, 2, 3, 65535)
             for start, span, owner in events), "scheduler accounting")
    print("SCHED_SAMPLE", hz, samples, slow, len(events))
    count,total,intervals=timer_samples(raw,hz)
    bank=re.findall(rb"\[TIMER_BANK\] observed=(\d+) stored=(\d+) selected=(\d+)\r?\n",raw)
    need(len(bank)==raw.count(b"[TIMER_BANK]")==1 and
         tuple(map(int,bank[0]))==(total,min(total,2048),len(intervals)),
         "retired timer coverage")
    print("IRQ_FULL",*full_timer(raw,count,total,intervals),flush=True)
    print("IRQ_BANK",total,min(total,2048),len(intervals),flush=True)
    print("IRQ_RETURNS",*exit_receipts(raw,intervals),flush=True)
    print("IRQ_TOTAL",count,total,len(intervals))
    for span in intervals:
        print("IRQ_INTERVAL",*span)
    solo = re.findall(rb"\[ONBOARD\] solo_irq saved=([1-9]\d*) disabled=true", raw)
    need(len(solo) == raw.count(b"[ONBOARD] solo_irq ") == 1,
         "unobserved timer path or failed restoration")
    need(int(solo[0]) > 1000, "expected sustained isolated timer activity")
    print("SERVO_IRQ bypassed", int(solo[0]), "locked", samples, "disabled", True)
    reads=re.findall(rb"\[ONBOARD\] bsp_reads=([1-9]\d*) disabled=true",raw)
    need(len(reads)==raw.count(b"[ONBOARD] bsp_reads=")==1 and int(reads[0])>=1000,
         "expected bounded supervisor activity and restoration")
    print("BSP_READ_WAITS",int(reads[0]),"disabled=true",flush=True)
    local,stops=desktop_window(raw,int(reads[0]),hz,256)
    print("BSP_ACTIVITY",*local,flush=True)
    print("BSP_STOP",*stops,flush=True)
    print("QUEUE_AUDIT",*queue_record(raw,stops[1]),flush=True)
    witness=parse_idle_trace(raw,arm,hz,int(reads[0]))
    print("IDLE_CLOCK",arm,hz,len(witness),hashlib.sha256(witness).hexdigest(),flush=True)
    for i in range(0,len(witness),250):
        print("IDLE_SAMPLE",i,witness[i:i+250].hex(),flush=True)
    snapshots=re.findall(rb"\[ONBOARD\] poll_budget=\[(\d+), (\d+), (\d+), (\d+), (\d+), (\d+)\]",raw)
    need(len(snapshots)==raw.count(b"[ONBOARD] poll_budget=")==1,"missing controller snapshot")
    frame,rate,calls,hints,extra,caps=map(int,snapshots[0])
    need(0<frame<=1801 and 100_000_000<=rate<=10_000_000_000 and 0<hints<=calls
         and 127*caps<=extra<=127*hints,"controller timing bounds")
    print("POLL_SNAPSHOT",frame,rate,calls,hints,extra,caps,flush=True)
    print("HINT_WORK",*work_counts(raw,(hints,extra)),flush=True)
    startup = re.findall(rb"\[ONBOARD\] startup resumed2=([1-9]\d*) resumed3=([1-9]\d*)", raw)
    loaded = re.findall(rb"\[ONBOARD\] loaded_ms=\[Some\((\d+)\), Some\((\d+)\), Some\((\d+)\)\]", raw)
    need(len(startup) == raw.count(b"[ONBOARD] startup ") == 1 and
         len(loaded) == raw.count(b"[ONBOARD] loaded_ms=") == 1, "startup missing")
    ctrl, model, vision = map(int, loaded[0])
    need(0 <= ctrl <= model <= vision < 3000 and b"[ONBOARD] readiness timeout" not in raw,
         "startup deadline")
    print("STARTUP_IDLE", int(startup[0][0]), int(startup[0][1]), ctrl, model, vision)
    need(raw.index(b"[ONBOARD] idle ") < raw.index(b"[ONBOARD] load_ns="),
         "load evidence before controller retirement")
    durations = worker_costs(raw, (ctrl,model,vision))
    print("LOAD_COST_SUMS", *(sum(n) for n in durations),flush=True)
    need(raw.count(b"[SERVO] khz-v1 duration_ms=60000 simulated_only=true") == 1, "profile")
    return raw


class Capture:
    def __init__(self):
        self.result = None

    def picture(self, image, seq):
        need(self.result is None and seq >= 120 and image.startswith(b"P6\n1280 800\n255\n"),
             "one full, live image")
        self.result = (hashlib.sha256(image).hexdigest(), seq)


def exercise(run, vm, verify):
    serial = SerialWatch()
    serial_reads = 0
    samples = []
    capture_mark = None
    dense_until = None
    parsed_at = None
    activation_wait = None
    last_short = None
    request_time = submit_time = observed_time = None
    capture = Capture()
    requested = False
    feed = run / "vision.bin"
    with feed.open("rb") as stream:
        edges = ClockEdges()
        fd = stream.fileno()
        edges.sample(fd)
        vm.start()
        buf = b""
        seq = 0
        while time.monotonic() + 7 < vm.until:
            need(vm.proc.poll() is None, "unexpected exit")
            dense = dense_until is not None and time.monotonic_ns() < dense_until
            cost_start=time.thread_time_ns()
            vm.cpu_policy.track_control(samples,dense)
            vm.cpu_policy.files.cpu+=time.thread_time_ns()-cost_start
            port = run / "serial.log"
            need(port.stat().st_size < 2**20, "serial bounds")
            log = port.read_bytes()
            serial_reads += 1
            serial.check(log)
            if not vm.cpu_policy.released:
                loaded=camera_loaded(log)
                if loaded is not None:
                    vm.cpu_policy.confirm_camera(stream,loaded)
            if b"[DESKTOP] boot screen=" in log:
                need(b"[SERVO] khz-v1 duration_ms=60000 simulated_only=true" in log, "profile")
            if capture.result is None:
                reading = time.monotonic_ns()
                buf += stream.read(65536)
                edges.sample(fd)
                while len(buf) >= 6:
                    need(buf[:4] == b"EYE1", "stream tag")
                    length = 8*(buf[5]+1)
                    if len(buf)<length:
                        break
                    chunk, buf = buf[:length], buf[length:]
                    need(binascii.crc_hqx(chunk[:-2],65535) == int.from_bytes(chunk[-2:],"little"),
                         "stream CRC")
                    if chunk[4:5] == b"L":
                        need(chunk[5] == 2 and seq == 0, "duplicate live camera marker")
                        seq = int.from_bytes(chunk[6:14],"little")
                        capture_mark = time.monotonic_ns()
                    elif not requested:
                        need(chunk[4:5] == b"A" and chunk[5] == 6 and not seq, "late screen request")
                        need(dense_until is None and vm.cpu_policy.released, "arm order")
                        parsed_at=time.monotonic_ns()
                        dense_until=parsed_at+61_000_000_000
                if not seq and not buf:
                    last_short = reading
                vm.display.drain(capture)
                if capture.result is not None:
                    observed_time = time.monotonic_ns()
                    # The entire camera backlog is still private to the live guest.
                    # Only the six-word arm and two-word marker may be on the wire.
                    live_bytes = os.fstat(stream.fileno()).st_size
                    need(requested and capture.result[1] == seq and not buf and
                         live_bytes == (1+6+1+2)*8 and CLOSED not in log,
                         "display readback must precede camera and controller drain")
                    print("NV_LIVE_CAPTURE marker=%d bytes=%d before_drain=true" % (seq,live_bytes))
                # This host delay is a photograph hint only. The telemetry,
                # image and its printed stamps determine the actual frame.
                if (not requested and seq >= 120 and capture_mark is not None
                        and time.monotonic_ns()-capture_mark >= 3_200_000_000):
                    target = run/"sim0120.ppm"
                    need(not os.path.lexists(target) and seq<240, "fresh screen request")
                    request_time = time.monotonic_ns()
                    vm.display.request(120,seq,target)
                    submit_time = time.monotonic_ns()
                    requested = True
            if CLOSED in log and b"[ONBOARD] idle " in log:
                need(capture.result is not None, "missing display frame")
                vm.frame = capture.result
                need(last_short and 0 < last_short <= capture_mark <= request_time <= submit_time <= observed_time
                     and request_time-capture_mark >= 3_200_000_000, "photo time order")
                print("PHOTO_CLOCK",capture_mark-last_short,request_time-capture_mark,
                      submit_time-capture_mark,observed_time-capture_mark,flush=True)
                edges.sample(fd)
                times = vm.display.times
                need(times and request_time <= times[0] <= submit_time and
                     times[-1] <= observed_time, "scanout request correlation")
                print("SCREEN_TIMES",*(n-capture_mark if n else 0 for n in times),flush=True)
                for row in edges.records(capture_mark):
                    print("HOST_EDGE", *row, flush=True)
                print("EDGE_SAMPLES", edges.count, flush=True)
                need(activation_wait is not None and activation_wait[1]==5_000_000 and
                     parsed_at<=activation_wait[0],"first observer wait")
                print("OUTER_ACTIVATION",activation_wait[0]-capture_mark,activation_wait[1],flush=True)
                first_dense=next(s[0] for s in samples if s[7])
                opened=edges.events[0][2]
                need(opened<=parsed_at<=first_dense<=capture_mark,"observed stream order")
                print("EDGE_REST_COUNTS",*edges.rests,flush=True)
                print("EDGE_ACTIVATION",opened-capture_mark,parsed_at-capture_mark,
                      first_dense-capture_mark,flush=True)
                print("EDGE_CADENCE first=return accepted=outer_poll", flush=True)
                need(serial.scans > 0 and serial.scans + serial.hits == serial_reads >= len(samples),
                     "serial coverage")
                print("SERIAL_OBSERVER reads", serial_reads, "scans", serial.scans, "equal", serial.hits,
                      "bytes_reused", serial.reused, "check_cpu_ns", serial.cpu_ns, flush=True)
                vm.observations = (capture_mark,samples)
                vm.cpu_policy.wake.origin=capture_mark
                verify()
                return
            loading=not vm.cpu_policy.released and b"[ONBOARD] init=" in log
            after_read=time.monotonic_ns()
            pause_ns=outer_pause_ns(loading,requested and capture.result is None,after_read,dense_until)
            if parsed_at is not None and activation_wait is None:
                activation_wait=(after_read,pause_ns)
            trace=vm.cpu_policy.wake if dense_until and after_read<dense_until else None
            edges.delay(fd,pause_ns/1e9,vm.cpu_policy.released,parsed_at is not None,trace)
    raise RuntimeError("no retirement before deadline")


def verify_provider(buf, font_source):
    # The pinned font is the only shared data here. Geometry, colors and
    # every expected glyph pixel are independent of the screen renderer.
    font = {chr(32+i):"".join(json.loads(row)) for i,row in
            enumerate(re.findall(r'^    (\["[.#]{5}".*?\]),',font_source,re.M))}
    need(len(font)==95 and len(buf)==1280*800*3, "pixel reference inputs")
    bg = bytes.fromhex("12141a")
    words = [(23,"System",bytes.fromhex("60b0ff")),
             (155,"NVDriver v0.4.0 | CPU",bytes.fromhex("8c94a4"))]
    expected = []
    for r in range(16):
        line = bytearray(bg*488)
        for left, phrase, ink in words:
            for k, char in enumerate(phrase):
                first = (left-13+16*k)*3
                start = (r//2)*5
                for col, bit in enumerate(font[char][start:start+5]):
                    if bit == "#":
                        at = first+col*6
                        line[at:at+6] = ink*2
        pos = (1280*(273+r)+13)*3
        need(buf[pos:pos+len(line)] == line, "NVDriver system heading row "+str(r))
        expected.append(line)
    print("NV_PIXELS 488x16 badge=NVDriver-v0.4.0 compute=CPU verified=7808",
          hashlib.sha256(b"".join(expected)).hexdigest())


def export_screen(vm, run):
    vm.display.save()
    image = run/"sim0120.ppm"
    core.ident(image)
    ppm = image.read_bytes()
    need(len(ppm)==16+1280*800*3 and hashlib.sha256(ppm).hexdigest()==vm.frame[0], "display readback")
    raw = ppm[16:]
    need(len(set(raw))>30, "empty display")
    payload = zlib.compress(raw,9)
    need(len(payload)<=125000 and zlib.decompress(payload)==raw, "display size")
    encoded = base64.b64encode(payload).decode("ascii")
    print("NV_SCREEN trigger",vm.frame[1],"width",1280,"height",800,"full",True)
    print("RGB_SHA",hashlib.sha256(raw).hexdigest(),len(encoded))
    for i in range(0,len(encoded),1800):
        print("RGB_TEST",i,encoded[i:i+1800])
    work = Path((run.parent/"location").read_text().strip())
    verify_provider(raw,(work/"revision-f/source/desktop/text/src/font.rs").read_text())


def with_cpu_report(work, report):
    # A short boot may never enter the measured section. Attempt every
    # scheduled report, without replacing the reason the guest stopped.
    try:
        work()
    except BaseException as primary:
        try:
            report()
        except BaseException as secondary:
            if not hasattr(primary, "add_note"):
                raise primary from secondary
            primary.add_note("secondary CPU report failure: " + type(secondary).__name__)
        raise
    report()


def check_cpu_report():
    for stage in (None, "boot", "display", "interrupt"):
        for reporting in (False, True):
            events = []
            original = KeyboardInterrupt() if stage == "interrupt" else RuntimeError("original")
            extra = RuntimeError("report")
            def work():
                events.append("boot")
                if stage == "boot":
                    raise original
                events.append("display")
                if stage:
                    raise original
            def report():
                events.append("report")
                if reporting:
                    raise extra
            expected = original if stage else extra if reporting else None
            try:
                with_cpu_report(work, report)
            except BaseException as actual:
                need(actual is expected, "replaced primary exception")
                if stage and reporting:
                    if hasattr(actual, "add_note"):
                        need(actual.__notes__ == ["secondary CPU report failure: RuntimeError"],
                             "lost secondary report")
                    else:
                        need(actual.__cause__ is extra, "lost secondary cause")
            else:
                need(expected is None, "lost failure")
            need(events == (["boot"] if stage == "boot" else ["boot","display"]) + ["report"],
                 "report order")
    print("CPU_REPORT primary=preserved combined=3 cases=8", flush=True)


def operate(run, media, verify, masks):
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
        shared, _, io = masks
        need(os.sched_getaffinity(0)==shared,"launch service core")
        # Linux applies the affinity to the calling thread. No preexec
        # callback, privilege, command wrapper or other process is needed.
        try:
            os.sched_setaffinity(0,io)
            need(os.sched_getaffinity(0)==io,"emulator placement")
            child = sp.Popen(launch, cwd=run, env=env, pass_fds=inherited,
                             close_fds=True, start_new_session=True, stdin=sp.DEVNULL, stdout=sp.DEVNULL, stderr=err,
                             bufsize=0)
        except BaseException:
            restore_observer(shared)
            raise
        vm = Monitor(child, channel)
        quit_ack = False
        handle = None
        try:
            handle = os.pidfd_open(child.pid)
            stack.callback(os.close, handle)
            restore_observer(shared)
            print("ENGINE_START",next(iter(io)),"observer",sorted(shared),flush=True)
            need(os.path.samefile("/proc/%d/exe" % child.pid, core.EMULATOR), "owned process")
            control.close()
            vm.cpu_policy = Placement(child, masks, stack)
            vm.display_peer = peer
            vm.display = reader
            def run_guest():
                exercise(run, vm, verify)
                vm.display.finish()
            def report_cpu():
                if hasattr(vm.cpu_policy, "before") and child.poll() is None:
                    vm.cpu_policy.report()
            with_cpu_report(run_guest, report_cpu)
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
                if row.startswith((b"[DESKTOP] boot screen=", b"[SERVO]", b"[APIC] timer:", b"[ONBOARD]", b"[VISION]", b"[PANIC]",
                                   b"[FATAL]", b"[SCANOUT]", b"[TEST:FAIL]", b"[TIMER]", b"[TIMER_BANK]", b"[TIMER_FULL]", b"[TIMER_EXIT]", b"[SYNC_MARKS]", b"[BOOT] ERROR")):
                    print("SERIAL", re.sub(rb"[^a-zA-Z0-9 ,_:.=/%()\[\]-]", b" ", row[:230]).decode())
        need(rc == 0 and quit_ack and not txt, "clean QMP retirement")
        log = retired(run)
        export_screen(vm, run)
        gate = check_servo(run, log)
        # On an assertion mismatch preserve the independent image and
        # guest retirement checks. The display verdict remains mandatory.
        try:
            confirm_view(run,vm.observations)
        except (ValueError,RuntimeError) as exc:
            print("TARGET_REFUSED",str(exc)[:120])
            DISPLAY_EVIDENCE.append(False)
        else:
            DISPLAY_EVIDENCE.append(True)
        return gate


def wire_crc(ns, um, speed):
    # Independent CDR1 reconstruction, binary64 values rounded by Python.
    w = bytearray(80)
    w[1] = 1
    struct.pack_into("<II", w, 4, *divmod(ns, 10**9))
    w[12], w[28], w[32], w[44], w[60] = 10, 1, 6, 1, 1
    w[16:26] = b"base_link\0"
    w[36:42] = b"slide\0"
    struct.pack_into("<d", w, 52, um / 1_000_000)
    struct.pack_into("<d", w, 68, speed / 1000)
    return binascii.crc_hqx(w, 65535)


def unpack(buf):
    kinds = dict(A=6, L=2, D=5, C=5, R=23, P=5, Z=8, B=4, N=16, K=15, X=1)
    rows = {k: [] for k in kinds}
    pos = 0
    order = []
    while pos < len(buf):
        need(pos+8 <= len(buf) and buf[pos:pos+4] == b"EYE1", "trace tag " + str(pos))
        k, count = chr(buf[pos+4]), buf[pos+5]
        size = 8 * (count + 1)
        need(k in kinds and count == kinds[k] and pos+size <= len(buf), "trace size")
        row = buf[pos:pos+size]
        need(binascii.crc_hqx(row[:-2], 65535) == int.from_bytes(row[-2:], "little"), "trace CRC")
        order.append(k)
        rows[k].append(struct.unpack("<" + count*"Q", row[6:-2]))
        pos += size
    need(all(len(rows[k]) == 1 for k in "ALDZBNX"), "trace singleton counts "+str({k:len(v) for k,v in rows.items()}))
    need(order[0] == "A" and "".join(order[order.index("B"):]) == "BN" + "K"*len(rows["K"]) + "X",
         "incomplete control drain")
    need(order[:2] == ["A","L"], "missing live camera marker")
    d = order.index("D")
    need(all(k in ("C","R","P") for k in order[2:d]) and
         order[d:d+3] == ["D","Z","B"], "interleaved camera drain")
    start = sum(8*(1+kinds[k]) for k in order[:2])
    length = sum(8*(1+kinds[k]) for k in order[2:d])
    need(0 < length <= 512*1024, "camera buffer bound")
    total = 0
    for byte in buf[start:start+length]:
        total = (((total << 7 | total >> 57) * 257) + byte) & 0xffffffffffffffff
    marker = rows["L"][0]
    first = next((row[:2] for row in rows["C"] if row[0] >= 120), None)
    need(marker == first and 120 <= marker[0] < 240, "stale camera marker")
    need(rows["D"] == [(d-2, length, 0, marker[0], total)], "camera drain count, loss or order")
    return rows


def signed(x):
    return x - 2**64 if x >= 2**63 else x


def verdict(epoch, rows):
    windows = []
    slow = []
    report = bytearray()
    peak = []
    last = epoch
    for i, (tick, wake, now, sent, end, *_) in enumerate(rows, 1):
        need(i == tick and last <= wake <= now <= sent <= end and now < epoch + 60_000_000_000, "release order "+str(i))
        idx = (now - epoch) // 1_000_000
        need(not windows or idx > windows[-1], "duplicate or catch-up release")
        windows.append(idx)
        due = epoch + idx*1_000_000
        if end >= due + 1_000_000:
            slow.append(idx)
        wait = wake - last
        if now - last > 1_250_000 or end >= due + 1_000_000 or now - due > 250_000:
            peak.append((max(wait, now-wake, sent-now, end-sent), idx, wait, now-wake, sent-now, end-sent))
        report.extend(struct.pack("<QII", now-epoch, sent-now, end-sent))
        last = end
    return windows, sorted(set(range(60_000))-set(windows)), slow, report, sorted(peak, reverse=True)


def camera_controls():
    def msg(k, *fields):
        part = b"EYE1"+bytes([ord(k),len(fields)])+struct.pack("<"+"Q"*len(fields),*fields)
        return part+struct.pack("<H",binascii.crc_hqx(part,65535))
    a = msg("A", *range(6))
    live = msg("L",120,301)
    c = msg("C",119,300,1,2,3)
    f = msg("C",120,301,2,3,4)
    r = msg("R",*range(23))
    p = msg("P",*range(5))
    body = c+f+r+p
    # Reference rotates with a quotient and remainder at the bit boundary.
    acc = 0
    for byte in body:
        top, low = divmod(acc, 2**57)
        acc = ((low*128+top)*257+byte) % 2**64
    stats = (4,len(body),0,120,acc)
    drain = msg("D",*stats)
    z = msg("Z",*range(8))
    end = msg("B",*range(4))+msg("N",*range(16))+msg("K",*range(15))+msg("X",1)
    start = a+live
    tail = drain+z+end
    valid = start+body+tail
    need(unpack(valid)["D"] == [stats], "valid capture refused")
    # Exercise the real parser with an independent length and rolling sum.
    # A full minute includes a final retirement after 1800 presentations.
    def fixture(batch, count):
        roll = 0
        for byte in batch:
            top, low = divmod(roll, 1 << 57)
            roll = ((low * 128 + top) * 257 + byte) % (1 << 64)
        return start + batch + msg("D", count, len(batch), 0, 120, roll) + z + end
    full = (f + r + p) * 1801
    close = (f + r + p) * 1820 + f + p
    need(len(full) == 518688 and len(close) == 524256, "packet layout")
    need(unpack(fixture(full, 5403))["D"][0][:3] == (5403, 518688, 0),
         "one minute receipt refused")
    need(unpack(fixture(close, 5462))["D"][0][:3] == (5462, 524256, 0),
         "full block refused")
    try:
        unpack(fixture(close + p, 5463))
    except RuntimeError as exc:
        need(str(exc) == "camera buffer bound", "wrong refusal of oversized block")
    else:
        raise RuntimeError("oversized block accepted")
    print("CAMERA_MINUTE accepted=518688,524256 refused=524304")
    bad = [
        a+body+tail, start+live+body+tail, a+msg("L",121,301)+body+tail,
        a+msg("L",120,300)+body+tail, a+c+live+f+r+p+tail,
        start+body+z+end, start+body+drain+tail, start+body+z+drain+end,
        start+c+f+p+r+tail, start+c+f+p+tail, start+body+p+tail,
        start+body[:-1]+bytes([body[-1]^1])+tail, valid[:-1],
        start+c+f+msg("K",*range(15))+p+tail,
    ]
    for i in range(len(stats)):
        incorrect = list(stats)
        incorrect[i] ^= 1
        bad.append(start+body+msg("D",*incorrect)+z+end)
    for i, test in enumerate(bad):
        try:
            unpack(test)
        except RuntimeError:
            continue
        raise RuntimeError("invalid camera control passed "+str(i))
    print("GUEST_BATCH_CONTROLS good=1 refused="+str(len(bad)))


def unpack_seconds(record):
    need(len(record)==16 and all(type(v) is int and 0<=v<1<<48 for v in record[2:12]),
         "bad packed seconds")
    return tuple((record[2+s%10]>>(8*(s//10)))&255 for s in range(60))


def full_rate(bins, issued, timely):
    return bins == (25,)*60 and issued == timely == 1500


def full_rate_controls():
    good = (25,)*60
    need(full_rate(good, 1500, 1500), "complete continuous inference")
    paused = (25,)*6 + (14,) + (25,)*53
    choices = [(good[:-1],1500,1500), (good+(25,),1500,1500),
               (good,1500,1499), (good,1499,1499), (good,1501,1501),
               (paused,1489,1489), (paused,1500,1500)]
    for i in range(60):
        altered = list(good)
        altered[i] -= 1
        altered[(i+1)%60] += 1
        choices.append((tuple(altered),1500,1500))
    need(len(choices)==67 and all(not full_rate(*v) for v in choices), "profile mismatch accepted")
    print("FULL_RATE accepted=1 refused=67 pause=off expected=1500", flush=True)


def check_seconds():
    stamp=[0,0]+[sum((i+10*k)<<(8*k) for k in range(6)) for i in range(10)]+[0]*4
    need(unpack_seconds(stamp)==tuple(range(60)), "neural bin order")
    for bad in [stamp[:-1],stamp+[0]]+[stamp[:2]+[x]+stamp[3:] for x in (-1,1<<48,True,0.5)]:
        try:
            unpack_seconds(bad)
        except RuntimeError:
            continue
        raise RuntimeError("bad cadence accepted")
    print("NEURAL_HISTORY seconds=60 invalid=6")


def audit_controls():
    check_seconds()
    full_rate_controls()
    def row(i, ns, end):
        return (i, ns, ns, ns+1, end)
    base = [row(i+1, 10+i*1_000_000, 99+i*1_000_000) for i in range(60000)]
    need(verdict(10, base)[1:3] == ([], []), "good grid")
    need(verdict(10, base[:-1])[1] == [59999], "tail loss")
    shifted = [(i-1, *rest) for i, *rest in base[1:]]
    need(verdict(10, shifted)[1] == [0], "head loss")
    need(verdict(10, [row(1, 10, 1_000_010)]+base[1:])[2] == [0], "exact edge")
    for bad in ([base[0], row(2, 100, 200)], [row(1, 5, 20)], [base[0], base[2]], [row(1, 10, 9)]):
        try:
            verdict(10, bad)
        except RuntimeError:
            pass
        else:
            raise RuntimeError("accepted bad timeline")
    print("GUEST_GRID_CONTROLS pass=8")


def verify_reserve(arm,ctrl,show=True):
    # Wake relative to the NEXT scheduled slot following the prior decision.
    # Recompute from the recorded decision timestamp, never from the marker.
    due=arm
    after=0
    previous_position=130000
    prior=[0,0,0,0]
    holds=[]
    for a in ctrl:
        tick,wake,now,_,_,position,speed,flags,*_=a
        expected=wake>=due+750000
        need(arm<=due<=wake<=now and 0<=flags<8 and bool(flags&4)==expected,
             "wrong reserve or early wake")
        if expected:
            need(flags&1 and not speed and position==previous_position and
                 list(a[8:12])==prior,"reserve moved or accepted advice")
            after=tick
            holds.append(tick)
        if speed and after:
            need(a[8]>=after,"pre-reserve advice reused")
        prior=list(a[8:12])
        previous_position=position
        due=arm+((now-arm)//1_000_000+1)*1_000_000
    if show:
        print("RESERVE_TRACE",len(holds),"sample",*holds[:16],flush=True)
    return holds


def reserve_controls():
    def row(i,x,v,tag,src,position=130000,finish=None):
        return [i,x,x if finish is None else finish,0,0,position,v,tag,src,0,0,src,0,0,1]
    a=row(1,750009,0,1,0)
    b=row(2,1750010,0,5,0)
    c=row(3,2000010,1,0,2,130001)
    d=row(4,4200000,0,5,2,130001)
    need(verify_reserve(10,[a,b,c,d],False)==[2,4],"threshold and hole")
    cross=row(2,1700010,0,1,0,finish=2050010)
    need(verify_reserve(10,[a,cross],False)==[],"acquisition crossing")
    count=0
    for k,i,wrong in [(0,1,9),(0,7,5),(1,1,1750009),(1,5,130001),(1,6,1),
                      (1,7,1),(1,7,4),(1,7,13),(1,8,1),(1,9,9),(1,10,9),(1,11,4),
                      (2,8,1),(3,7,1)]:
        bad=[r[:] for r in [a,b,c,d]]
        need(bad[k][i]!=wrong,"duplicate negative")
        bad[k][i]=wrong
        try:
            verify_reserve(10,bad,False)
        except RuntimeError:
            count+=1
            continue
        raise AssertionError("invalid reserve command accepted")
    print("RESERVE_CONTROLS accepted=2 refused="+str(count),flush=True)


def input_times(log,rows,show=True):
    proofs=re.findall(rb"\[SERVO\] sampled=(\d+) retained=(\d+)",log)
    need(proofs==[(str(len(rows)).encode(),b"16")] and len(rows)>=16
         and log.count(b"[SERVO] sampled=")==1,"complete sample seal")
    item=rb"\[ACQUIRE\] (\d+) (\d+) (\d+) (\d+) (\d+) (\d+) (\d+) (\d+)\r?(?=\n)"
    peaks=[tuple(map(int,m)) for m in re.findall(item,log)]
    need(log.count(b"[ACQUIRE]")==len(peaks)==16,"complete ranking")
    clocks=re.findall(rb"\[ONBOARD\] sched hz=(\d+) samples=\d+ slow=\d+", log)
    need(len(clocks)==1 and 1_000_000<=int(clocks[0])<=100_000_000_000,"TSC calibration")
    hz=int(clocks[0])
    seen=set()
    for slot,(number,tick,wake,now,a,b,c,d) in enumerate(peaks):
        need(number==slot and 1<=tick<=len(rows) and tick not in seen
             and tuple(rows[tick-1][:3])==(tick,wake,now)
             and 0<wake<=now and 0<a<=b<=c<=d<2**64, "acquisition row or stamp")
        seen.add(tick)
    need(sorted(t[3]-t[2] for t in peaks)==sorted(t[2]-t[1] for t in rows)[-16:],
         "not the sixteen longest intervals")
    # The multiset cannot see swapped ticks with equal durations.
    # Reconstruct the exact retained tick at each index as well.
    keep=[]
    for tick,wake,now,*_ in rows:
        item=now-wake
        if len(keep)<16:
            keep.append((item,tick))
        else:
            j=min(range(16),key=lambda idx:keep[idx][0])
            if item>keep[j][0]:
                keep[j]=(item,tick)
    if show:
        print("READ_HZ",hz,"samples",len(rows))
        for entry in peaks:
            print("READ_TSC",*entry)
    need(keep==[(v[3]-v[2],v[1]) for v in peaks],"acquisition identity at each index")
    return peaks


def input_controls():
    data=[(n+1,n*100+1,n*100+1+n//2) for n in range(24)]
    header=b"[SERVO] sampled=24 retained=16\r\n[ONBOARD] sched hz=2600000000 samples=72 slow=0\r\n"
    def row(i,actual=None):
        n=(i+8)%16+8 if actual is None else actual
        return ("[ACQUIRE] %d %d %d %d 80 90 100 120\r\n" % (i,*data[n])).encode()
    body=b"".join(row(i) for i in range(16))
    good=header+body
    need(len(input_times(good,data,False))==16,"valid ranking")
    bad=[good.replace(b"sampled=24",b"sampled=23"),good.replace(b"retained=16",b"retained=17"),
         header+good,good.replace(b"hz=2600000000",b"hz=0"),
         good.replace(row(2),b""),good+row(5),good.replace(row(1),row(1,8)),
         good.replace(row(1),row(1,0)),good.replace(row(0),row(1)),
         good.replace(b"0 17 1601 1609",b"0 17 1601 1610"),
         good.replace(b"0 17 1601 1609",b"0 17 1600 1609"),
         good.replace(b"80 90",b"0 90"),good.replace(b"80 90",b"95 90"),
         good.replace(b"90 100",b"110 100"),good.replace(b"100 120",b"100 99"),
         good.replace(b"100 120",b"100 18446744073709551616")]
    need(len(bad)==16 and len(set(bad))==16 and good not in bad,"distinct ranking controls")
    for broken in bad:
        try:
            input_times(broken,data,False)
        except RuntimeError:
            continue
        raise AssertionError("invalid TSC ranking accepted")
    print("READ_CONTROL accepted=1 refused=16",flush=True)
    ties=header+row(0,17)+row(1,16)+body[len(row(0))+len(row(1)):]
    need(ties!=good and data[16][2]-data[16][1]==data[17][2]-data[17][1],"same-length swap")
    try:
        input_times(ties,data,False)
    except RuntimeError as err:
        need("acquisition identity at each index" in str(err),"wrong rejection for tied readings")
    else:
        raise AssertionError("swapped equal-duration samples accepted")
    print("READ_TIE rejected=1",flush=True)


def poll_times(log, arm, rows, show=True):
    # Reconstruct the original release grid from the previous decision.
    # A delayed wake or read cannot advance its own nominal due.
    seals = re.findall(rb"\[SERVO\] polled=(\d+) retained=(\d+)\r?(?=\n)",log)
    need(seals==[(str(len(rows)).encode(),b"7")] and log.count(b"[SERVO] polled=")==1 and
         len(rows)>=7,"missing polling seal")
    fmt=rb"\[POLL\]"+rb" (\d+)"*16+rb"\r?(?=\n)"
    actual=[tuple(map(int,m)) for m in re.findall(fmt,log)]
    need(len(actual)==log.count(b"[POLL]")==7,"poll record count")
    expected,prior_end=[],[]
    due=arm
    for i,(tick,wake,now,sent,end,*_) in enumerate(rows,1):
        need(tick==i and 0<due<=wake<=now<=sent<=end and
             (not prior_end or prior_end[-1]<=wake),"invalid scheduled wake")
        pair=(wake-due,tick,due,wake)
        if len(expected)<7:
            expected.append(pair)
        else:
            j=min(range(7),key=lambda n:expected[n][0])
            if pair[0]>expected[j][0]:
                expected[j]=pair
        due=arm+((now-arm)//1_000_000+1)*1_000_000
        prior_end.append(end)
    for i,item in enumerate(actual):
        slot,tick,due,wake,done,first,n,a,t,b,c,d,slow,gap,total,jump=item
        need(slot==i and max(item)<2**64 and
             (wake-due,tick,due,wake)==expected[i],"misranked polling trace")
        prev=prior_end[tick-2] if tick>1 else 0
        need((done==0)==(tick==1) and done<=first and 0<first<=c<=d and n>0
             and d-c<=slow<=total<=d-first and gap<=d-first-total
             and total<=n*slow and d-first-total<=(n-1)*gap and
             jump<=wake-prev,"polling duration")
        if n==1:
            need((a,t,b,first,gap,total,slow,jump)==
                 (0,0,0,c,0,d-c,d-c,wake-prev if prev else 0),"one probe")
        else:
            need(first<=a<=b<=c and 0<t<due and prev<=t and c-b<=gap
                 and b-a<=slow and t+jump>=wake and total>=(d-c)+(b-a)
                 and (n!=2 or (first==a and gap==c-b and slow==max(d-c,b-a)
                      and total==d-c+b-a and jump==max(wake-t,t-prev if prev else 0))),
                 "invalid boundary probes")
    if show:
        print("POLL_CHECK samples",len(rows),"retained",len(actual))
        for v in actual:
            print("POLL_TSC",*v)
    return actual


def poll_controls():
    arm=1_000_000
    rows=[]
    trace=[]
    for tick in range(1,10):
        due=tick*1_000_000
        wake=due+10
        rows.append((tick,wake,wake+10,wake+40,wake+50))
        first=tick*4_000_000
        done=first-400 if tick>1 else 0
        if tick==1:
            trace.append([0,tick,due,wake,0,first,1,0,0,0,first,first+20,20,0,20,0])
        else:
            trace.append([tick-1,tick,due,wake,done,first,2,first,due-90,first+10,
                          first+50,first+70,20,40,30,999850])
    def pack(items):
        return b"[SERVO] polled=9 retained=7\r\n"+b"".join(
            ("[POLL] "+" ".join(map(str,v))+"\r\n").encode() for v in items)
    good=pack(trace[:7])
    poll_times(good,arm,rows,False)
    bad=[good+good,pack(trace[:6]),pack(trace[:8]),good.replace(b"polled=9",b"polled=8"),
         good.replace(b"[POLL]",b"[POLLX]",1),good.replace(b"retained=7",b"retained=8")]
    for tick,column,value in [(0,4,1),(0,6,0),(0,7,1),(0,14,21),(1,0,5),(1,1,8),(1,2,10),
                              (1,3,0),(1,4,0),(1,5,0),(1,7,2),(1,8,2_000_000),
                              (1,9,0),(1,10,1),(1,11,1<<64),(1,12,19),(1,13,39),
                              (1,14,31),(1,15,999849)]:
        changed=[v.copy() for v in trace[:7]]
        changed[tick][column]=value
        bad.append(pack(changed))
    swapped=[v.copy() for v in trace[:7]]
    swapped[1][1:],swapped[4][1:]=swapped[4][1:],swapped[1][1:]
    bad.append(pack(swapped))
    for forged in bad:
        try:
            poll_times(forged,arm,rows,False)
        except RuntimeError:
            continue
        raise RuntimeError("accepted an altered polling trace")
    print("POLL_CONTROLS good=1 refused=%d"%len(bad),flush=True)


def tail_evidence(log,rows,show=True):
    # No in-mission output apart from the first flip and failures. A
    # successful sparse entry comes from the observed DISPI page value.
    transfers=re.findall(rb"(?m)^\[SCANOUT\] retired transfers=(\d+)\r?$",log)
    need(len(transfers)==log.count(b"[SCANOUT] retired")==1,"transfer count")
    count=int(transfers[0])
    need(3<=count<2**32,"transfer range")
    prefix=b"[SCANOUT] flip="
    seen=[tuple(map(int,x)) for x in re.findall(rb"(?m)^\[SCANOUT\] flip=(\d+) page=(\d+)\r?$",log)]
    ordered=[1,2,3]+[1<<p for p in range(2,count.bit_length())]
    need(seen==[(v,(v-1)%3+1) for v in ordered] and log.count(prefix)==len(seen),
         "page milestone readbacks")
    drained=b"[SERVO] drained="
    mark=b"[SCANOUT] retired transfers="
    seal=b"[SERVO] delivery="
    need(log.count(drained)==log.count(seal)==log.count(CLOSED)==1 and
         log.index(prefix)<log.index(drained)<log.index(mark)<log.index(prefix+b"2 page=") and
         log.rindex(prefix)<log.index(seal)<log.index(CLOSED),"postmortem order")
    receipt=re.findall(rb"(?m)^\[SERVO\] delivery=(\d+) peak=(\d+) marks=(\d+) (\d+) (\d+) (\d+)\r?$",log)
    need(len(receipt)==1 and bool(rows),"publication seal")
    n,t,a,b,c,d=map(int,receipt[0])
    peak=max(rows,key=lambda r:r[3]-r[2])
    need(n==len(rows) and t==peak[0] and 0<a<=b<=c<=d<2**64,"publication maximum")
    if show:
        print("DELIVERY_AUDIT",n,t,peak[3]-peak[2],a,b,c,d,"transfers",count,flush=True)


def tail_controls():
    rows=[[1,6,10,10],[2,10,11,29],[3,29,30,48]]
    first=b"[SCANOUT] flip=1 page=1\n"
    data=b"[SERVO] drained=3 after_reap=true\r\n[SCANOUT] retired transfers=9\r\n"
    bank=b"[SCANOUT] flip=2 page=2\n[SCANOUT] flip=3 page=3\n[SCANOUT] flip=4 page=1\n[SCANOUT] flip=8 page=2\n"
    tag=b"[SERVO] delivery=3 peak=2 marks=2 3 3 7\r\n"
    good=first+data+bank+tag+CLOSED+b"\n"
    tail_evidence(good,rows,False)
    bad=[good.replace(data,b""), good+tag,good+first,good.replace(bank,b""),
         good.replace(b"transfers=9",b"transfers=16"),good.replace(b"flip=3 page=3",b"flip=3 page=2"),
         first+bank+data+tag+CLOSED+b"\n",good.replace(b"delivery=3",b"delivery=2"),
         good.replace(b"peak=2",b"peak=3"),good.replace(b"peak=2",b"peak=1")]
    for delta in [b"0 3 3 7",b"2 3 1 7",b"2 3 4 3",b"4 1 3 7",b"2 3 3 18446744073709551616"]:
        bad.append(good.replace(b"2 3 3 7",delta))
    for altered in bad:
        try:
            tail_evidence(altered,rows,False)
        except RuntimeError:
            continue
        raise RuntimeError("invalid retired evidence accepted")
    print("RETIRE_CONTROLS good=1 refused=%d"%len(bad),flush=True)


def check_servo(run, log):
    source = run / "vision.bin"
    need(0 < source.stat().st_size <= 8*1024*1024, "bounded trace")
    events = source.read_bytes()
    r = unpack(events)
    print("GUEST_BATCH records=%d bytes=%d rejected=%d marker=%d sum=%016x" % r["D"][0])
    arm, end, period, count = r["B"][0]
    need(arm > 0 and (end-arm, period, count) == (60_000_000_000, 1_000_000, 60_000), "contract")
    need(r["A"] == [(arm, 33_333_333, 90_000_000, 96, 64, 1)], "sensor contract")
    need(re.findall(rb"\[ONBOARD\] armed=(\d+) ", log) == [str(arm).encode()], "arm identity")
    ctrl = r["K"]
    need(ctrl and r["X"] == [(len(ctrl),)] and
         log.count(b"[SERVO] drained=%d after_reap=true" % len(ctrl)) == 1, "reaped report")
    windows, missed, late, report, peak = verdict(arm, ctrl)
    reserved=set(verify_reserve(arm,ctrl))
    # Postmortem only. Include the first row and the final observation.
    for phase, col in (("receive",2),("decide_publish",3),("report",4)):
        spans=sorted(row[col]-row[col-1] for row in ctrl)
        print("SERVO_PHASE",phase,"count",len(spans),"p99_ns",spans[(99*len(spans)-1)//100],
              "max_ns",spans[-1],"over_100us",sum(n>100_000 for n in spans))
    buf = base64.b64encode(zlib.compress(report,9)).decode("ascii")
    print("SERVO_GRID epoch_ns",arm,"period_ns",period,"windows",count,
          "issued",len(ctrl),"missed",len(missed),"late",len(late),
          "first_holes",missed[:16],"first_late",late[:16])
    print("SERVO_CLOCK",len(ctrl),hashlib.sha256(report).hexdigest(),len(buf))
    for n in range(0,len(buf),3000):
        print("SERVO_CHUNK",n,buf[n:n+3000])
    print("FIRST_WINDOW start_ns",ctrl[0][2]-arm,"ros_ns",ctrl[0][3]-ctrl[0][2],"end_ns",ctrl[0][4]-arm)
    print("GUEST_DELAYS max_phase_ns slot since_last_end_ns acquire_ns ros_ns report_ns")
    for row in peak[:12]:
        print("GUEST_DELAY",*row)
    m = r["N"][0]
    per_sec = unpack_seconds(m)
    print("GUEST_NETWORK complete",m[0],"max_ns",m[1],"within_2ms",m[13],"per_second",*per_sec,
          "digest",m[12],"last_tick",m[14],"last_when",m[15])
    print("GUEST_CAMERA",len(r["C"]),len(r["R"]),len(r["P"]),"retired",*r["Z"][0])
    need(sum(per_sec) == m[0] and m[0] >= 300 and min(per_sec) > 0 and
         m[1] > 0 and 0 < m[14] <= len(ctrl) and ctrl[m[14]-1][2] <= m[15] < end,
         "inference throughout")
    shots = {}
    overlap = 0
    for seq, ns, digest, tick, um in r["C"]:
        need(seq > 0 and seq not in shots and 0 < tick <= len(ctrl) and ctrl[tick-1][2] <= ns and
             ctrl[tick-1][5] == um, "camera motion input")
        overlap += int(ctrl[tick-1][6] != 0)
        shots[seq] = (ns, digest)
    confirmed = set()
    for i, row in enumerate(r["R"],1):
        serial, seq, ns, digest, start, finish, label, box, score, limit, why, tick, now, um = row[:14]
        need(serial == i and 0 < tick <= len(ctrl), "vision ordering")
        a = ctrl[tick-1]
        need(0 <= row[17] <= 3, "live control flags")
        need((now, um, row[16], row[17] | (4 if tick in reserved else 0), seq, limit | (why << 16)) ==
             (a[2],a[5],a[6],a[7],a[12],a[13]), "vision/use identity")
        if seq:
            need(shots.get(seq) == (ns,digest) and arm <= ns <= start <= finish <= now and label <= 14,
                 "vision result binding")
            confirmed.add(seq)
    moves = 0
    active = set()
    stopped = 0
    capped = 0
    for j, a in enumerate(ctrl):
        tick, wake, now, sent, done, um, v, flags, adv, sensed, finished, seq, frame, packed, crc = a
        speed = signed(v)
        limit, why = packed & 65535, packed >> 16
        need(20_000 <= um <= 480_000 and limit in (0,48,160) and abs(speed) <= limit and why <= 8,
             "motion bounds")
        need(wire_crc(now, um, speed) == crc, "ROS JointState mismatch "+str(tick))
        if flags & 1:
            stopped += 1
            need(not speed, "moving on hold")
        elif speed:
            moves += 1
            capped += int(limit == 48)
            active.add(seq)
            need(0 < adv < tick <= adv+2 and ctrl[adv-1][2] == sensed and
                 sensed <= finished <= now <= sensed+2*period and seq > 0, "stale decision")
            need(frame in confirmed and shots[frame][0] <= now < shots[frame][0]+90_000_000,
                 "unconfirmed frame")
        if (j == 0 and windows[j] != 0) or (j > 0 and (windows[j] != windows[j-1]+1 or
                ctrl[j-1][4] >= arm + (windows[j-1]+1)*period)):
            need(speed == 0, "lost deadline must hold")
    print("GUEST_MOTION moves",moves,"holds",stopped,"unique_advice",len(active),
          "limited",capped,"confirmed_frames",len(confirmed),"moving_frames",overlap,"ros_verified",len(ctrl))
    need(len(confirmed) >= 100 and overlap >= 25 and moves >= 1000 and len(active) >= 500 and
         capped > 0 and stopped > 0 and len(r["P"]) > 0, "no meaningful overlap")
    # The guest has been reaped. Only the parsed, typed synthetic lab channel
    # is retained. Never include host state, serial logs, RAM or user input.
    frozen = base64.b64encode(zlib.compress(events, 8)).decode("ascii")
    print("EYE_RECEIPT",len(events),hashlib.sha256(events).hexdigest(),len(frozen))
    for off in range(0,len(frozen),3000):
        print("EYE_CHUNK",off,frozen[off:off+3000])
    input_times(log,ctrl)
    poll_times(log,arm,ctrl)
    tail_evidence(log,ctrl)
    # All 1800 live intervals plus the real terminal exposure. An advisory
    # pause spans 450 ms in second seven. No gap or catch-up credit.
    covered = (list(shots)==list(range(1,1802)) and confirmed==set(range(1,1801))
               and len(r["R"])==1801 and tuple(r["Z"][0])==(1801,1801,0,1801,0,1800,0,0))
    neural = full_rate(per_sec, m[0], m[13])
    print("FULL_WORKLOAD exposures_and_labels",covered,"neural_cadence",neural,flush=True)
    return not missed and not late and covered and neural


def digest(raw):
    return hashlib.sha256(raw).hexdigest()


def confirm_view(run, observations):
    mark,samples=observations
    need(mark is not None and len(samples)>2, "observation missing")
    # Offsets refer to the host's receipt of L. This does not assign a
    # specific host wait, ready interval or CPU stall to a guest deadline.
    need(any(row[7] for row in samples) and all(len(row)==8 for row in samples),
         "missing scheduler samples")
    print("HOST_SWITCHES samples",len(samples),"dense",sum(row[7] for row in samples),
          "voluntary",samples[-1][5]-samples[0][5],"nonvoluntary",samples[-1][6]-samples[0][6],flush=True)
    evidence=json.dumps([(a-mark,b-mark,*counts) for a,b,*counts in samples],
                        separators=(",",":")).encode("ascii")
    buf=base64.b64encode(zlib.compress(evidence,9)).decode("ascii")
    print("CONTROL_HOST",len(samples),digest(evidence),len(buf))
    for offset in range(0,len(buf),3000):
        print("CONTROL_TRACE",offset,buf[offset:offset+3000])
    work=Path((run.parent/"location").read_text().strip())
    font_source=(work/"revision-f/source/desktop/text/src/font.rs").read_text()
    need(digest(font_source.encode())=="57ee272738e2c117457ce099d39197aef523a6ffd1181ab49d90574be5576136",
         "source font identity")
    font={chr(32+i):"".join(json.loads(row)) for i,row in
          enumerate(re.findall(r'^    (\["[.#]{5}".*?\]),',font_source,re.M))}
    grid={k:[list(row) for row in values] for k,values in unpack((run/"vision.bin").read_bytes()).items()}
    report=visible_camera((run/"sim0120.ppm").read_bytes()[16:],grid,font,True)
    report.update(check_exposure_set(grid))
    need(report["recognized"]>0 and report["slow"] and report["blocking"],"no reaction")
    original=(run/"sim0120.ppm").read_bytes()[16:]
    # Deliberately corrupt only in-memory copies. The transport digest
    # has already passed, so these exercise the semantic checks.
    for col,line in [(31,615),(222,742),(243,617),(254,652),(243,706),(459,595),
                     (191,559),(31,559),(531,767),(1139,767),(243,729),(243,683)]:
        bad=bytearray(original)
        bad[(line*1280+col)*3]^=128
        try:
            visible_camera(bad,grid,font,True)
        except (ValueError,RuntimeError):
            continue
        raise RuntimeError("bad camera evidence accepted")
    try:
        visible_camera(original,grid,font,False)
    except (ValueError,RuntimeError):
        report["negative_controls"]=13
    else:
        raise RuntimeError("target misread as clear")
    print("TARGET_PROOF",json.dumps(report,sort_keys=True))


# Independent reference for the published synthetic targets and belt.
# No real camera or training material is needed for this replay.

def synthetic_view(seq, micrometres):
    need(1 <= seq <= 1801 and 0 <= micrometres <= 500000, "exposure geometry")
    # Repeat the stimulus alone, preserving chronological IDs on the wire.
    seq = (seq-1)%300+1
    millimetres = micrometres // 1000
    shift = seq % 200 + millimetres
    def belt(x, y):
        if x not in range(2,94) and y not in range(2,62):
            return 18*2048+48*32+27
        if x in (36,59):
            return 2*2048+12*32+7
        if min(y,63-y)<8 and (x+shift)%20 < 2:
            return 3*2048+11*32+7
        if y in (7,56) or x in (2,93):
            return 2*2048+9*32+6
        return 2048+128+4+32*(((x+shift)//4 ^ (y//4)) & 1)
    values = [belt(i%96,i//96) for i in range(6144)]
    lap,step = divmod(seq-1,96)
    present = lap in (0,2) and 18<=step<78
    if present:
        centre = 17 if step<30 else 17+3*(step-29) if step<40 else 48 if step<56 else 49+3*(step-55) if step<66 else 79
        width = 26+(millimetres//48 + step//8)%4
        x0 = centre + min(1,millimetres//150-1) - width//2
        y0 = 30+(seq//6)%5 - width//2
        gain = 224 + (7*(seq//5))%52
        # The public fixture is cyan with a moving highlight. It occupies
        # the class called "Rubber duck" in the UI, independent of predictions.
        pose,qtr = divmod((step-18)//5,4)
        theta = math.radians((25,55,27)[pose]+90*qtr)
        hx,hy = (19+round(10*f(theta)) for f in (math.cos,math.sin))
        axis = [(i*40+20)//width for i in range(width)]
        for j,ty in enumerate(axis):
            for i,tx in enumerate(axis):
                dx,dy=abs(2*tx-39),abs(2*ty-39)
                x,y=x0+i,y0+j
                if dx>=34 or dy>=34 or dx+dy>58 or not (0<=x<96 and 0<=y<64):
                    continue
                shine = int((tx-hx)**2+(ty-hy)**2<12)
                colors = (3+2*shine,26+4*shine,27+2*shine)
                a,b,c = (min(top,(k*gain+128)//256) for k,top in zip(colors,(31,63,31)))
                values[y*96+x] = 2048*a+32*b+c
    checksum=14695981039346656037
    for word in values:
        checksum=((checksum^word)*1099511628211)&0xffffffffffffffff
    return values,checksum,present

def check_exposure_set(rows):
    actual = {row[1]: row for row in rows["R"] if row[1] and row[10] not in (0,6,7)}
    total,matched,side,stop=0,0,0,0
    for f,_,signature,_,um in rows["C"]:
        values,checksum,on_belt=synthetic_view(f,um)
        need(signature==checksum, "fixture mismatch at frame %d"%f)
        total += int(on_belt)
        if f in actual:
            r=actual[f]
            need(r[6]==(10 if on_belt else 0), "target class disagreement")
            if on_belt:
                xy=[(k%96,k//96) for k,w in enumerate(values)
                    if w%32 >= 8 and 2<=k%96<94 and 2<=k//96<62]
                u,v=zip(*xy)
                want=bytes([min(u),min(v),max(u)-min(u)+1,max(v)-min(v)+1])
                need(r[7].to_bytes(4,'little')==want,"foreground extent")
                side+=int(r[9:11]==[48,2])
                stop+=int(r[9:11]==[0,3])
                matched+=1
    return dict(verified=len(rows['C']),targets=total,recognized=matched,slow=side,blocking=stop)
def camera_image(values,box,ink):
    # Each RGB565 sample expands to a two by two tile. Outline only the
    # four corners, following the specified 9 by 2 outside markers.
    target=bytearray()
    for y in range(64):
        stripe=bytearray()
        for p in values[96*y:96*(y+1)]:
            stripe+=bytes([(p>>11)*255//31, (p//32%64)*255//63, (p%32)*255//31])*2
        target+=stripe*2
    if box:
        x,y,w,h=box.to_bytes(4,'little')
        for j in range(-2,2*h+2):
            for i in range(-2,2*w+2):
                a=min(i+2,2*w+1-i)
                b=min(j+2,2*h+1-j)
                if min(a,b)<2 and max(a,b)<9:
                    at=3*((2*y+j)*192+2*x+i)
                    target[at:at+3]=ink
    return bytes(target)

def visible_camera(raw, rows, font, target):
    need(len(raw)==3072000 and len(font)==95,"display inputs")
    bg=bytes([12,22,34])
    panel=bytes([24,40,57])
    text=bytes([232,243,253])
    teal=bytes([75,226,191])
    dim=bytes([160,181,203])
    yellow=bytes([255,197,100])
    def region(x,y,w,h):
        return b"".join(raw[(i*1280+x)*3:(i*1280+x+w)*3] for i in range(y,y+h))
    def match(x,y,wanted,ink,scale=1,background=bg):
        out=bytearray()
        for j in range(8):
            stripe=bytearray()
            for ch in wanted:
                for pixel in font[ch][j*5:j*5+5]+"...":
                    stripe+=(ink if pixel=="#" else background)*scale
            out+=stripe*scale
        return out==region(x,y,len(wanted)*8*scale,8*scale)
    def number(x,y,digits,scale=1,back=bg):
        chars=[]
        for k in range(digits):
            possible=[v for v in "0123456789" if match(x+k*8*scale,y,v,dim,scale,back)]
            need(len(possible)==1,"screen digits at %d,%d"%(x+k*8*scale,y))
            chars.extend(possible)
        return int("".join(chars))
    seq=number(459,595,3)
    need(match(443,595,"F "+str(seq),dim),"camera stamp")
    tick=number(1139,767,4,2,panel)
    need(match(1059,767,"TICK "+str(tick),dim,2,panel),"control stamp")
    need(1<=tick<=len(rows["K"]),"unknown tick")
    live = rows["K"][tick-1]
    need(live[0]==tick and live[12]==seq, "motion display frame identity")
    speed=signed(live[6])
    position=(live[5]+500)//1000
    need(live[7] in (0,2), "motion flags")
    veto=live[7]==2
    direction="LIMIT" if veto else ("LIVE LEFT" if speed<0 else "LIVE RIGHT")
    color=yellow if veto else teal
    need(speed and match(31,559,str(position),text,2) and
            match(191,559,str(speed),color,2) and match(483-16*len(direction),408,direction,color,2),"motion panel")
    need(match(531,767,direction,color,2,panel) and
            match(723,767,str(position)+" mm",text,2,panel) and
            match(867,767,str(speed)+" mm/s",color,2,panel),"live motion strip")
    shot,=[c for c in rows["C"] if c[0]==seq]
    readings=[r for r in rows["R"] if r[1]==seq and r[11]<=tick and r[2:4]==shot[1:3]
              and match(243,706,"Decision tick  "+str(r[11]),dim)]
    need(len(readings)==1, "decision tick")
    r=readings[0]
    need(any(p[:2]==[r[0],seq] and p[2]<=tick for p in rows["P"]), "unacknowledged image")
    label,box,score,cap=r[6:10]
    need(live[13]==cap+65536*r[10] and abs(speed)<=cap and live[2]-shot[1] in range(90000000),"expired or above limit")
    if target:
        need(211<=seq<=223 and label==10 and cap==48 and r[10]==2 and box and
                rows["K"][shot[3]-1][6]!=0,"expected a moving off-axis target")
    else:
        need((label,box,score,cap)==(0,0,100,160),"expected clear belt")
    ink=yellow if target else teal
    name="Rubber duck" if target else "Clear belt"
    need(match(243,617,name,text,2),"displayed class")
    word="SLOW" if target else "OPEN"
    need(match(254,652,word+"  /  "+str(cap)+" mm/s max",ink,1,panel),"displayed speed limit")
    detail="Match margin   "+str(score)+"%" if target else "No object in view"
    need(match(243,729,detail,dim),"recognition detail")
    elapsed=(r[5]-r[4])//100000
    age=[a for a in range(90) if match(243,683,
        "AI  %d.%d ms   Age %d ms"%(elapsed//10,elapsed%10,a),text)]
    need(len(age)==1 and abs((live[2]-shot[1])//1000000-age[0])<=2,"camera age")
    values,check,visible=synthetic_view(seq,shot[4])
    need(check==shot[2] and visible==target,"image provenance")
    expected=camera_image(values,box,ink)
    need(expected==region(31,615,192,128),"camera or corners")
    return dict(frame=seq,tick=tick,decision=r[11],speed_mm_s=speed,position_mm=position,
                ceiling_mm_s=cap,age_ms=age[0],name=name,margin=score,
                image_pixels=24576,camera_sha256=digest(expected))


def simulate(mode, run, media, verify):
    need(mode == "simulation" and not EVIDENCE, "simulation only")
    work = Path((run.parent / "location").read_text().strip())
    need(work.parent == run.parent, "shared work parent")
    bind(work)
    verify()
    display.controls()
    placement_controls()
    survey_controls()
    slice_controls()
    audit_controls()
    camera_controls()
    input_controls()
    poll_controls()
    tail_controls()
    pit_controls()
    ack_controls()
    continuation_controls()
    desk_controls()
    edge_controls()
    serial_controls()
    wake_controls()
    wake_reader_controls()
    wake_reader_cost()
    wait_channel_controls()
    timer_controls()
    full_timer_controls()
    exit_controls()
    hint_controls()
    worker_cost_controls()
    supervisor_controls()
    desktop_controls()
    reserve_controls()
    with workers() as masks:
        EVIDENCE.append(operate(run, media, verify, masks))
    verify()
    bind(work)


if __name__ == "__main__":
    try:
        core.main(simulate)
    finally:
        print("LOCK_ABSENT", not os.path.lexists(core.LOCK), flush=True)
    need(EVIDENCE == [True] and not os.path.lexists(core.LOCK), "guest deadline or full concurrent workload check failed")
    need(DISPLAY_EVIDENCE == [True], "missing or mismatched display proof")
    print("GUEST_SERVO_PASS windows=60000 period_ns=1000000 missed=0 late=0 synthetic_only=true")
