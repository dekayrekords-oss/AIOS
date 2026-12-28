"""Read-only A24 virtual joint archive. No actuator command interface."""
import binascii
import collections
import hashlib
import json
import os
import re
import select
import struct
import threading
import time

from witness import parse

MS=1_000_000
S=1000*MS
SIZE=176
MAGIC=b'A15!'

def observation(b):
    if len(b)!=SIZE or b[:4]!=MAGIC or binascii.crc_hqx(b[:174],65535)!=int.from_bytes(b[174:],'little'):
        return None
    fields=struct.unpack('<4xI4Q9IhH4BIIH80s2x',b)
    (tick,sample,sent,source,done,cause,seq,missed,holds,accepted,moving,painted,over,um,v,goal,flags,lamp,cpu,model,gap,nonce,hz,cdr)=fields
    if not (0<tick<1<<21 and 0<sample<=sent<=sample+40*MS and seq<=cause<tick
            and source<=done<=sample and accepted<=seq and over<=holds<=tick and moving<=tick-holds
            and 20000<=um<=480000 and abs(v)<=160 and 20<=goal<=480 and flags<=3 and lamp<=7
            and cpu==2 and model==4 and 0<nonce<1<<24 and hz==250):
        return None
    if (flags&1 and v) or (not flags&1 and (not seq or not source or sample-source>8*MS or tick-cause>2)):
        return None
    if source and done-source>40*MS:return None
    expected=struct.pack('<4siII10s2xII6s2xI4xdI4xdI',b'\x00\x01\x00\x00',*divmod(sample,10**9),
                         10,b'base_link\0',1,6,b'slide\0',1,um/1e6,1,v/1e3,0)
    if expected!=cdr:return None
    return dict(tick=tick,sample=sample,sent=sent,source=source,finish=done,cause=cause,seq=seq,
                skips=missed,holds=holds,accepted=accepted,moving=moving,painted=painted,over=over,
                um=um,speed=v,goal=goal,flags=flags,lamp=lamp,gap=gap,nonce=nonce,cdr=cdr)


# COM3 carries an exact-grid representation. The last two bytes of each row
# bind it to the actual CDR published by the producer, including sub-mm motion.
# This is an error-detecting checksum, not a trust or authentication boundary.
STREAM=b'A18!'
DEEP_STREAM=b'A24!'
DEEP_DEPTH=144
RECORD=struct.Struct('<QQI208s')
PENDING=192
def request(state,nonce,through,subscribe=False,extended=False):
    assert type(state)==int and (0<=state<8 or state==255)
    assert type(nonce)==int and 0<nonce<1<<24
    assert type(through)==int and 0<=through<1<<21
    assert type(subscribe) is bool
    assert type(extended) is bool and (not extended or subscribe)
    r=(b'SA' if extended else b'S9' if subscribe else b'S8')+bytes([state])+nonce.to_bytes(3,'little')+struct.pack('<I',through)
    return r+struct.pack('<H',binascii.crc_hqx(r,65535))

def exact_cdr(stamp,um,v,crc):
    if not (0<stamp<(1<<31)*10**9 and 20000<=um<=480000 and -160<=v<=160):return None
    wire=struct.pack('<4siII10s2xII6s2xI4xdI4xdI',b'\x00\x01\x00\x00',*divmod(stamp,10**9),
                     10,b'base_link\0',1,6,b'slide\0',1,um/1e6,1,v/1e3,0)
    return wire if binascii.crc_hqx(wire,65535)==crc else None

def burst_size(n):
    return (100+10*n+15)//16*16 if 0<=n<=10 else 0

FINAL=b'F20!'
DEEP_FINAL=b'F24!'
# One credit-bound record after both producers have retired. Size includes
# the header, checked rows, zero padding and the final CRC.
def end_size(n,extended=False):
    return (18+14*n+15)//16*16 if 0<=n<=(DEEP_DEPTH if extended else 48) else 0

def end_batch(b,nonce,through,stamp,extended=False):
    if len(b)<32 or b[:4]!=(DEEP_FINAL if extended else FINAL) or len(b)!=end_size(b[7],extended):return None
    if not 0<nonce<1<<24 or int.from_bytes(b[4:7],'little')!=nonce:return None
    if binascii.crc_hqx(b[:-2],65535)!=int.from_bytes(b[-2:],'little'):return None
    end,echo=struct.unpack_from('<II',b,8)
    if not (0<=through==echo<=end<1<<21 and end>0):return None
    n=b[7]
    if n!=min(DEEP_DEPTH if extended else 48,end-through) or any(b[16+14*n:-2]):return None
    rows=[]
    for i,(ns,state,check) in enumerate(struct.iter_unpack('<QIH',b[16:16+14*n])):
        if ns<=stamp:return None
        wire=exact_cdr(ns,state&524287,(state>>19)-160,check)
        if wire is None:return None
        rows.append((end-n+1+i,ns,wire));stamp=ns
    return end,rows

PRESENT=b'P19!'
PRESENT_RECORD=struct.Struct('<Q16s')
# Leave 1,040 bytes/s for up to 62.5 notices/s at 16 bytes each, and
# headroom. The remainder is the absolute A18 credit pacing ceiling.
BURST_BUDGET=10480

def take_record(trace,extended=False):
    """None requires more bytes. Empty means corruption and consumed input."""
    if len(trace)<4:return None
    stream,final=(DEEP_STREAM,DEEP_FINAL) if extended else (STREAM,FINAL)
    kind=trace[:4]
    if kind==final:
        if len(trace)<8:return None
        length=end_size(trace[7],extended)
        if not length:
            del trace[0];return b''
    elif kind==PRESENT:
        length=16
    elif kind==stream:
        if len(trace)<97:return None
        length=burst_size(trace[96])
        if not length:
            del trace[0];return b''
    else:
        # Preserve an incomplete 4-byte magic across reads.
        start=min((k for k in (trace.find(stream,1),trace.find(PRESENT,1),trace.find(final,1)) if k>0),default=len(trace)-3)
        del trace[:start];return b''
    if len(trace)<length:return None
    block=bytes(trace[:length])
    if binascii.crc_hqx(block[:-2],65535)!=int.from_bytes(block[-2:],'little'):
        del trace[0];return b''
    del trace[:length]
    return block

def unpack_burst(b,through,extended=False):
    if not (len(b)>=112 and b[:4]==(DEEP_STREAM if extended else STREAM) and len(b)==burst_size(b[96])):return None
    if binascii.crc_hqx(b[:-2],65535)!=int.from_bytes(b[-2:],'little'):return None
    tick,sample=struct.unpack_from('<IQ',b,4)
    if not 0<=through<=tick<1<<21 or not tick:return None
    count,span=b[96:98]
    if span!=min(DEEP_DEPTH-1 if extended else 47,max(0,tick-through-1)) or count!=min(10,span):return None
    if any(b[98+count*10:-2]):return None
    um,v=struct.unpack_from('<Ih',b,72)
    wire=exact_cdr(sample,um,v,int.from_bytes(b[94:96],'little'))
    if wire is None:return None
    # Keep the previous validator for the full state, age, masks and policy.
    head=MAGIC+b[4:94]+wire
    full=head+struct.pack('<H',binascii.crc_hqx(head,65535))
    current=observation(full)
    if current is None:return None
    oldest=tick-span
    previous=0
    rows=[]
    for k,(age,packed,check) in enumerate(struct.iter_unpack('<IIH',b[98:98+count*10])):
        at=sample-age
        if not previous<at<sample:return None
        source=exact_cdr(at,packed & 0x7ffff,(packed>>19)-160,check)
        if source is None:return None
        previous=at
        rows.append((oldest+k,at,source))
    # The current sample is available to chat even if an older contiguous
    # run still has to be drained. Never forward it twice to the ROS reader.
    if span==count and tick>through:rows.append((tick,sample,wire))
    return current,full,rows

class PresentationClock:
    """Latest completion is independent from ROS decoding and AI inference."""
    def __init__(self):
        self.cv=threading.Condition()
        self.last=(0,0,0,0)
        self.count=0
        self.missed=0

    def receive(self,block,ns):
        # take_record has already validated the checksum and length.
        seq=int.from_bytes(block[4:7],'little')
        tick=int.from_bytes(block[7:10],'little')
        delay=int.from_bytes(block[10:14],'little')
        with self.cv:
            then,prev,source,_=self.last
            if ns<then or not prev<seq<=tick or not source<tick<1<<21:return False
            self.last=(ns,seq,tick,delay)
            self.count+=1;self.missed+=seq-prev-1
            self.cv.notify_all()
            return True


def controls():
    clock_controls()
    live_controls()
    # Reject a corrupt suffix without consuming the next valid record.
    sample = struct.pack('<QIH', 4000000, 250000 | (160 << 19), 0)
    good = request(255, 17, 0, True, True)
    assert good[:10] == b"SA\xff\x11\0\0\0\0\0\0" and len(good) == 12
    hdr = DEEP_FINAL + b"\x11\0\0\x01" + struct.pack("<II", 1, 0)
    def pack(body):
        return body + struct.pack("<H", binascii.crc_hqx(body, 65535))
    bad = pack(hdr + sample)
    assert end_batch(bad, 17, 0, 0, True) is None
    cdr = struct.pack("<4siII10s2xII6s2xI4xdI4xdI", b"\0\1\0\0", 0, 4000000, 10,
                      b"base_link\0", 1, 6, b"slide\0", 1, 0.25, 1, 0., 0)
    pkt = pack(hdr + sample[:-2] + struct.pack("<H", binascii.crc_hqx(cdr, 65535)))
    assert end_batch(pkt, 17, 0, 0, True) == (1, [(1, 4000000, cdr)])
    for key in ((16,0,0), (17,1,0), (17,0,4000000)):
        assert end_batch(pkt, *key, extended=True) is None
    for i in range(len(pkt)):
        damaged = bytearray(pkt)
        damaged[i] ^= 1
        assert end_batch(damaged, 17, 0, 0, True) is None
        trace = bytearray(pkt[:i])
        assert take_record(trace, True) is None
        trace.extend(pkt[i:])
        assert take_record(trace, True) == pkt and not trace
    print("ROS_CONTROLS crc=32 partial=32 stale=1 cursor=1 nonce=1 invalid_cdr=1", flush=True)


class FrameClock:
    """Timestamp only the bytes belonging to one record, excluding prior P19 marks."""

    def __init__(self):
        self.first = self.last = self.gap = self.at = self.reads = 0
        self.frames = collections.defaultdict(list)
        self.previous = self.previous_sent = 0
        self.marks = 0

    def incoming(self, pending, now):
        if not pending:
            self.first = now
            self.gap = self.at = self.reads = 0
        else:
            assert self.first and self.last <= now
            if now - self.last > self.gap:
                self.gap = now - self.last
                self.at = pending
        self.last = now
        self.reads += 1

    def complete(self, block, issue, received, head, cursor):
        # A second record in the same pipe read starts at this same timestamp.
        if block[:4] == PRESENT:
            self.marks += 1
        elif block[:4] == DEEP_STREAM:
            assert issue <= self.first <= self.last <= received
            tick, sample, sent = struct.unpack_from("<IQQ", block, 4)
            nonce = int.from_bytes(block[88:91], "little")
            history, behind = block[96:98]
            total = received - issue
            start, drain, parse_ns = self.first - issue, self.last - self.first, received - self.last
            assert total == start + drain + parse_ns and burst_size(history) == len(block)
            row = (total, start, drain, parse_ns, self.gap, self.reads, behind)
            self.frames[len(block)].append(row)
            if total >= 65*MS:
                print("CREDIT_SLOW", "nonce", nonce, "tick", tick, "advance", tick-head,
                      "size", len(block), "behind", behind, "through", cursor, "reads", self.reads,
                      "us", total//1000, "first", start//1000, "drain", drain//1000,
                      "parse", parse_ns//1000, "gap", self.gap//1000, "at", self.at,
                      "sample_to_pack", (sent-sample)//1000,
                      "pack_interval", (sent-self.previous_sent)//1000 if self.previous_sent else 0,
                      "marks", self.marks, flush=True)
            self.previous, self.previous_sent = nonce, sent
            self.marks = 0
        self.incoming(0, self.last)

    def stalled(self, trace, issued, now, waiting, cursor):
        size = age = tick = behind = 0
        reply = trace[:4] == DEEP_STREAM
        if reply and len(trace) >= 98:
            size = burst_size(trace[96])
            behind = trace[97]
            tick, sample, sent = struct.unpack_from("<IQQ", trace, 4)
            age = (sent-sample)//1000
        print("CREDIT_TIMEOUT", "nonce", waiting, "last", self.previous, "through", cursor,
              "bytes", len(trace), "expected", size, "tick", tick, "behind", behind,
              "us", (now-issued)//1000, "sample_to_pack", age,
              "first", (self.first-issued)//1000 if reply else -1,
              "drain_so_far", (self.last-self.first)//1000 if reply else -1,
              "quiet", (now-self.last)//1000 if reply else -1,
              "gap", self.gap//1000 if reply else -1, "at", self.at if reply else -1,
              "reads", self.reads if reply else 0, "marks", self.marks, flush=True)

    def report(self):
        for length, rows in sorted(self.frames.items()):
            # First five columns are nanoseconds. Last two are counts.
            values = []
            for k, col in enumerate(zip(*rows)):
                v = sorted(col)
                div = 1000 if k < 5 else 1
                values.append([v[i]//div for i in (len(v)//2, len(v)*95//100, -1)])
            print("CREDIT_PROFILE", "size", length, "n", len(rows),
                  "us_total_start_drain_parse_gap_reads_behind", values, flush=True)


def clock_controls():
    # Read boundaries may cross records. A mark is never a response byte.
    count = 0
    for history in range(11):
        size = burst_size(history)
        header = bytearray(size-2)
        header[:4] = DEEP_STREAM
        struct.pack_into("<IQQ", header, 4, 102, 400, 450)
        header[88] = 9
        header[96:98] = bytes([history, history])
        def pack(data):
            return bytes(data) + struct.pack("<H", binascii.crc_hqx(data, 65535))
        mark = pack(PRESENT+bytes(10))
        burst = pack(header)
        stream = mark+burst+mark
        for boundary in range(1, len(stream)):
            timing = FrameClock()
            trace = bytearray()
            complete = []
            for when, chunk in ((100, stream[:boundary]), (150, stream[boundary:])):
                timing.incoming(len(trace), when)
                trace.extend(chunk)
                while True:
                    block = take_record(trace, True)
                    if block is None:
                        break
                    assert block
                    timing.complete(block, 50, when+5, 100, 97)
                    complete.append(block)
            assert not trace and complete == [mark, burst, mark]
            first = 100 if boundary > 16 else 150
            last = 150 if boundary < 16+size else 100
            assert timing.frames == {size: [(last-45, first-50, last-first, 5, last-first,
                                            1+int(first != last), history)]}
            assert timing.previous == 9 and timing.marks == 1
            count += 1
    print("CREDIT_CLOCK_SPLITS", count, flush=True)


class LiveHead:
    """Single reader of the wire. Consumers only take an immutable snapshot.

    A24 includes a complete current CDR even when its history prefix does
    not reach that sample. The archive remains the only ordered ROS stream.
    """
    def __init__(self):
        self.last = ((0, 0, 0, 0), 0, 0)
        self.last_cdr = None
        self.pending = {}
        self.heads = self.verified = self.repeated = self.max_pending = 0

    def publish(self, current, cursor, issued):
        # Only called after validation of the record, current CDR and RTT.
        now = (current["tick"], current["sample"], current["um"], current["speed"])
        tick, stamp, _, _ = now
        cdr = current["cdr"]
        previous = self.last[0]
        assert issued > 0 and len(cdr) == 80
        assert 0 <= tick - cursor <= DEEP_DEPTH, ("unrecoverable cursor", tick, cursor)
        if tick == previous[0]:
            assert now == previous and cdr == self.last_cdr, "conflicting live sample"
            self.repeated += 1
            # A duplicate must never make an old observation younger.
            return
        assert tick > previous[0] and stamp > previous[1], "regressed live sample"
        assert tick > cursor and tick not in self.pending
        assert len(self.pending) < DEEP_DEPTH
        self.pending[tick] = (stamp, cdr)
        self.heads += 1
        self.max_pending = max(self.max_pending, len(self.pending))
        self.last_cdr = cdr
        # Keep host and guest clocks separate. Age is bounded by the full
        # request interval plus the guest's own sample-to-pack interval.
        self.last = (now, issued, current["sent"] - stamp)

    def archived(self, tick, stamp, cdr):
        if tick in self.pending:
            assert self.pending[tick] == (stamp, cdr), "live/archive disagreement"
            del self.pending[tick]
            self.verified += 1

    def finish(self):
        assert self.heads and not self.pending and self.heads == self.verified
        print("LIVE_HEAD unique", self.heads, "matched", self.verified, "repeated", self.repeated,
              "max_pending", self.max_pending, flush=True)


def live_controls():
    def row(tick):
        # The wire decoder is tested separately. These are opaque payloads
        # for the live-versus-archive identity check.
        return dict(tick=tick, sample=tick*MS, sent=tick*MS+10, um=250000,
                    speed=0, cdr=struct.pack("<I",tick)*20)

    def refuse(fn, *args):
        try:
            fn(*args)
        except AssertionError:
            return
        raise AssertionError("invalid head accepted")

    heads = LiveHead()
    for tick in range(1, DEEP_DEPTH+1):
        heads.publish(row(tick), 0, tick)
        snap = heads.last
        heads.publish(row(tick), 0, tick+1)
        assert snap == heads.last and snap[0][0] == tick
    assert len(heads.pending) == heads.max_pending == DEEP_DEPTH
    last = row(DEEP_DEPTH)
    broken = bytes(80)
    refuse(heads.publish, row(DEEP_DEPTH+1), 0, 250)
    refuse(heads.publish, row(DEEP_DEPTH-1), 0, 250)
    refuse(heads.publish, dict(last, speed=1), 0, 250)
    refuse(heads.publish, dict(last, cdr=broken), 0, 250)
    refuse(heads.archived, 1, MS, broken)
    refuse(heads.archived, 1, MS+1, row(1)["cdr"])
    refuse(heads.finish)
    for tick in range(1, DEEP_DEPTH+1):
        heads.archived(tick, tick*MS, row(tick)["cdr"])
    assert not heads.pending and heads.heads == heads.verified == heads.repeated == DEEP_DEPTH
    heads.publish(last, DEEP_DEPTH, 260)
    assert not heads.pending and heads.last == snap
    refuse(heads.publish, dict(row(DEEP_DEPTH+1), sample=MS), DEEP_DEPTH, 261)
    print("LIVE_CONTROLS capacity", DEEP_DEPTH, "refusals", 8, flush=True)



class DispatchTrace:
    """Observe only our own QMP-selected controller vCPU, while the child lives."""
    def __init__(self, child):
        self.child = child
        self.stop = threading.Event()
        self.snapshots = []
        self.thread = self.error = None

    def __enter__(self):
        return self

    def __exit__(self, *_):
        if self.thread is not None:
            self.stop.set()
            self.thread.join(2)
            assert not self.thread.is_alive()
            if self.error is not None:
                raise RuntimeError("controller timing sampler failed") from self.error

    def begin(self, cpus):
        assert self.thread is None and self.child.poll() is None
        tasks = {c["cpu-index"]: c["thread-id"] for c in cpus}
        assert sorted(tasks) == [0, 1, 2, 3] and len(set(tasks.values())) == 4
        pid, tid = self.child.pid, tasks[1]
        root = "/proc/%d/task/" % pid
        for t in tasks.values():
            assert type(t) is int and t > 0 and t != pid
            with open(root+str(t)+"/status") as f:
                fields = dict(s.rstrip().split(":", 1) for s in f if s.startswith(("Tgid:","Pid:","Uid:")))
            assert int(fields["Tgid"]) == pid and int(fields["Pid"]) == t
            assert int(fields["Uid"].split()[0]) == os.getuid()
        self.pictures = []
        print("DISPATCH_HOST allowed", sorted(os.sched_getaffinity(0)),
              "workers", [sorted(os.sched_getaffinity(tasks[i])) for i in range(4)], flush=True)
        self.thread = threading.Thread(target=self.run, args=(root+str(tid)+"/schedstat",),
                                       name="controller-times", daemon=True)
        self.thread.start()


    def run(self, filename):
        try:
            with open(filename, "rb", buffering=0) as stream:
                while not self.stop.is_set():
                    data = os.pread(stream.fileno(), 160, 0)
                    at = time.monotonic_ns()
                    used, waited, slices = map(int, data.split())
                    self.snapshots.append((at, used, waited, slices))
                    assert len(self.snapshots) < 225000
                    self.stop.wait(.001)
        except BaseException as exc:
            self.error = exc

    def profile(self):
        spans = sorted((b-a)//1000 for _,_,a,b in self.pictures)
        if spans:
            print("CAPTURE_PROFILE",len(spans),"us_median_p95_max",
                  [spans[i] for i in (len(spans)//2,len(spans)*95//100,-1)],
                  "at_least_4ms",sum(v>=4000 for v in spans),flush=True)

    def summarize(self, pairs, origin, joints, bins):
        from bisect import bisect_left, bisect_right
        from statistics import median
        samples = self.snapshots
        assert len(samples)>100 and len(pairs)>200 and not self.thread.is_alive()
        assert all(t[0]>s[0] and t[1]>=s[1] and t[2]>=s[2] and t[3]>=s[3]
                   for s,t in zip(samples, samples[1:]))
        # At each echoed nonce the guest pack lies between host write and
        # first byte. Estimate relative clock rate from far-apart narrow pairs.
        assert all(a<=b for g,a,b in pairs)
        def narrow(group):
            return min(group, key=lambda row: row[2]-row[1])
        def mid(pair):
            return (pair[1]+pair[2])//2
        step = len(pairs)//20
        anchors = [narrow(pairs[i*step:(i+1)*step]) for i in range(20)]
        rate = median((mid(b)-mid(a))/(b[0]-a[0])
                      for i,a in enumerate(anchors) for b in anchors[i+10:])
        assert .90 < rate < 1.10
        guest = [p[0] for p in pairs]
        assert guest == sorted(guest)
        def estimate(tick):
            at = bisect_left(guest, tick)
            recent = pairs[max(0,at-65):at+65]
            low = max(i+round((tick-g)*rate) for g,i,r in recent)
            high = min(r+round((tick-g)*rate) for g,i,r in recent)
            # This is a correlation aid only. Never alter the raw guest clock.
            return (low+high)//2, high-low
        stamps = [v[0] for v in samples]
        left = max(0,bisect_left(stamps,estimate(origin)[0])-1)
        right = min(len(samples)-1,bisect_left(stamps,estimate(joints[len(bins)][0])[0]))
        region = samples[left:right+1]
        waits = [b[2]-a[2] for a,b in zip(region,region[1:])]
        probes = [b[0]-a[0] for a,b in zip(region,region[1:])]
        print("DISPATCH_SUMMARY probes",len(probes),"run_ms", (region[-1][1]-region[0][1])//MS,
              "ready_wait_ms",(region[-1][2]-region[0][2])//MS,"slices",region[-1][3]-region[0][3],
              "max_wait_us",max(waits)//1000,"max_probe_us",max(probes)//1000,
              "clock_ppm",round((rate-1)*1000000),flush=True)
        print("DISPATCH_TAIL ge_us", [500,1000,2000,3000,4000,5000],
              "wait", [sum(t>=v*1000 for t in waits) for v in (500,1000,2000,3000,4000,5000)],
              "probe_gap", [sum(t>=v*1000 for t in probes) for v in (500,1000,2000,3000,4000,5000)],
              flush=True)
        # Bookend the complete raw frame exchange. The emulator may hold
        # shared resources for only part of this interval. Keep it separate
        # from any judgement made on the original guest timestamps.
        assert len(self.pictures)==171
        assert all(a<=b and t<=s for t,s,a,b in self.pictures)
        assert all(x[3]<y[2] for x,y in zip(self.pictures,self.pictures[1:]))
        starts = [r[2] for r in self.pictures]
        ends = [r[3] for r in self.pictures]
        elapsed = sorted((b-a)//1000 for _,_,a,b in self.pictures)
        epoch = estimate(origin)[0]
        print("CAPTURE_DURATION count",len(elapsed),"us_min_median_p95_max",
              [elapsed[i] for i in (0,len(elapsed)//2,len(elapsed)*95//100,-1)],flush=True)
        for i in range(0,len(starts),15):
            print("CAPTURE_RAW",i,[[t,s,(a-epoch)//1000,(b-epoch)//1000]
                  for t,s,a,b in self.pictures[i:i+15]],flush=True)
        groups = [[0]*4 for _ in range(2)]
        for k,(prev,curr) in enumerate(zip([-1]+bins,bins),1):
            skipped = curr-prev-1
            due = origin+(prev+1)*4*MS
            at,width = estimate(due)
            end = at+round(4*MS*rate)
            j = bisect_left(ends, at-2*MS)
            overlap = 0
            record = None
            for t,s,a,b in self.pictures[j:j+2]:
                length = min(end,b)-max(at,a)
                if record is None or length>overlap:
                    overlap = length
                    record = [t,s,(a-at)//1000,(b-at)//1000,width//1000]
            hit = groups[int(bool(skipped))]
            hit[0]+=1
            if record:
                hit[1]+=int(overlap>0)
                hit[2]+=int(overlap>=2*MS)
                hit[3]+=int(overlap>=4*MS*rate-1)
            if skipped and hit[0]<=48:
                print("CAPTURE_GAP",k,"target_seq_start_end_uncertainty_us",record,flush=True)
        print("CAPTURE_MATCH intervals_any_half_full healthy",groups[0],"miss",groups[1],flush=True)
        def context(at):
            center, width = estimate(at)
            # Include one sample after the release to cover a dispatch
            # charged on switch-in, and use the same window for controls.
            a = max(0, bisect_right(stamps, center-5*MS)-1)
            b = min(len(stamps)-1, bisect_left(stamps, center+MS))
            return [width//1000, (samples[b][2]-samples[a][2])//1000,
                    (samples[b][1]-samples[a][1])//1000, (stamps[b]-stamps[a])//1000]
        counts = [0,0,0,0]
        healthy = [0,0,0,0]
        def add(row, bucket):
            bucket[0] += 1
            for j, threshold in enumerate([1000,2000,4000],1):
                bucket[j] += int(row[1] >= threshold)
        missing = 0
        for index, (prev, curr) in enumerate(zip([-1]+bins,bins),1):
            point = joints[index][0]
            skipped = curr-prev-1
            if skipped:
                missing += skipped
                row = context(point)
                add(row, counts)
                if counts[0] <= 48:
                    print("DISPATCH_SKIP tick",index,"lost",skipped,"late_us",
                          (point-origin-(prev+1)*4*MS)//1000,
                          "alignment_wait_run_span_us",row,flush=True)
            elif index % 37 == 0:
                add(context(point),healthy)
        print("DISPATCH_MATCH lost",missing,"events_ge1_ge2_ge4",counts,
              "control_ge1_ge2_ge4",healthy,flush=True)


class Tap:
    def __init__(self, tx, rx):
        self.tx, self.rx = tx, rx
        self.starting = False
        self.halt = threading.Event()
        self.delay_tail = threading.Event()
        self.abort = threading.Event()
        self.error = None
        self.joints = {}
        self.alignment = []
        self.live = LiveHead()
        # Foreground sets a monotonic turn number. Only the ROS reader
        # manages the history cursor and verifies reassembly.
        self.challenge = 0
        self.cdr = hashlib.sha256()
        self.clock = PresentationClock()
        self.thread = threading.Thread(target=self.pump, name="ROS-observer", daemon=True)

    def start(self):
        assert not self.starting
        self.starting = True
        self.thread.start()

    def check(self):
        if self.error is not None:
            raise RuntimeError("ROS observer failure") from self.error

    def close(self):
        self.abort.set()
        if self.starting:
            self.thread.join(1)
            assert not self.thread.is_alive()

    def retire(self):
        assert self.starting and not self.halt.is_set()
        self.halt.set()
        self.thread.join(2)
        self.check()
        assert not self.thread.is_alive() and self.final == len(self.joints)

    def pump(self):
        try:
            self.read()
        except BaseException as e:
            self.error = e

    def append(self, rows):
        for tick, ns, msg in rows:
            assert tick == len(self.joints) + 1, ("discontinuity", tick, len(self.joints))
            assert tick < 100000 and len(msg) == 80
            sec, rem = struct.unpack_from("<iI", msg, 4)
            position, speed = struct.unpack_from("<d8xd", msg, 52)
            assert ns == sec*S+rem and rem < S
            u, v = round(position*1e6), round(speed*1000)
            if tick > 1:
                prior, origin, _ = self.joints[tick-1]
                dt = ns-prior
                assert dt > 0 and (dt <= 20*MS or v == 0)
                assert u == origin + (1 if v >= 0 else -1) * (abs(v)*dt//MS)
            self.live.archived(tick, ns, msg)
            self.joints[tick] = ns, u, v
            self.cdr.update(struct.pack("<Q", tick) + msg)

    def read(self):
        nonce = asked = waiting = due = end = final = traffic = 0
        issued = cursor = head = sample = bursts = latest = 0
        pauses = lag = head_end = joined = 0
        blocked = False
        turn = since = resume = fresh = 0
        rejoined = []
        quiet_at = quiet_head = quiet_first = quiet_join = 0
        freeze = advances = stop_ns = at_stop = 0
        trace = bytearray()
        poll_at = time.monotonic_ns()
        widest = this_gap = max_read = max_parse = max_reply = max_sensor = 0
        last_tick = 0
        waits = []
        timing = FrameClock()
        while not self.abort.is_set():
            now = time.monotonic_ns()
            widest = max(widest, now - poll_at)
            this_gap = max(this_gap, now - poll_at)
            poll_at = now
            assert not final or now < end, "retirement suffix timeout"
            if self.halt.is_set() and not final:
                nonce += 1
                final = nonce
                stop_ns, at_stop = now, waiting
                msg = request(255, final, cursor, True, True)
                assert os.write(self.tx, msg) == len(msg)
                end = now + 1000*MS
            elif not final and not waiting and now >= due:
                nonce += 1
                waiting = nonce
                asked = cursor
                msg = request(0, waiting, asked, True, True)
                assert os.write(self.tx, msg) == len(msg)
                this_gap = 0
                issued = now
            if not final and waiting:
                if now-issued >= 120*MS:
                    timing.stalled(trace, issued, now, waiting, cursor)
                    timing.report()
                assert now-issued < 120*MS, ("credit timeout", waiting, head, "elapsed_us", (now-issued)//1000, "partial", len(trace), "marks", self.clock.count, "received", traffic, "poll_gap_ns", this_gap, "global_gap_ns", widest, "peak_reply_ns", max_reply)
            wait = .003 if waiting or final else min(.003, max(0, (due-now)/S))
            if not select.select([self.rx], [], [], wait)[0]:
                continue
            piece = os.read(self.rx, 4096)
            read_at = time.monotonic_ns()
            traffic += len(piece)
            if piece:
                timing.incoming(len(trace), read_at)
            trace.extend(piece)
            while True:
                block = take_record(trace, True)
                if block is None:
                    break
                assert block, "invalid record"
                received = time.monotonic_ns()
                first_byte = timing.first
                timing.complete(block, issued, received, head, cursor)
                if block[:4] == PRESENT:
                    assert self.clock.receive(block, received)
                    continue
                if block[:4] == DEEP_FINAL:
                    assert final and not trace
                    stamp = self.joints[cursor][0]
                    answer = end_batch(block, final, cursor, stamp, True)
                    assert answer is not None
                    self.final, suffix = answer
                    previous = self.live.verified
                    pending = len(self.live.pending)
                    assert freeze == cursor and head - cursor >= 60 and advances >= 4
                    assert 64 <= len(suffix) <= DEEP_DEPTH
                    assert self.final - cursor == len(suffix)
                    assert pending >= advances and 0 < stop_ns <= received < end
                    self.append(suffix)
                    self.live.finish()
                    assert self.live.verified - previous == pending
                    # Stop may supersede an as yet unpacked request. If the
                    # stream packet was already started it must finish first.
                    assert not waiting or waiting == at_stop == final - 1
                    print("TAIL_RECONCILED cursor", cursor, "head", head, "last", self.final,
                          "samples", len(suffix), "bytes", len(block), "advances", advances,
                          "verified", pending, "open_at_stop", at_stop, "superseded", waiting,
                          "stop_to_final_ns", received - stop_ns, flush=True)
                    assert quiet_at and quiet_join >= quiet_first > quiet_head >= 6600
                    assert rejoined == [2, 4, 6] and not since
                    print("CREDIT_RETIRE outstanding", waiting, "stop", final,
                          "suffix", len(suffix), flush=True)
                    assert self.final == len(self.joints) >= head >= cursor > 1000
                    assert bursts > 200 and self.clock.count > 12
                    assert head_end and 60 <= head_end-lag <= 110 and joined >= head_end
                    waits.sort()
                    timing.report()
                    print("TELEMETRY_TIMING", "replies", len(waits), "highest_at", last_tick,
                          "p95_ns", waits[95*len(waits)//100], "max_ns", max_reply,
                          "host_gap_ns", widest, "issue_to_read_ns", max_read,
                          "read_to_parse_ns", max_parse, "guest_sample_send_ns", max_sensor, flush=True)
                    print("TELEMETRY samples", self.final, "bursts", bursts, "marks", self.clock.count,
                          "tail", len(suffix), "max_live_age_ns", latest, "cdr_sha", self.cdr.hexdigest())
                    print("RECOVERY archive_at", lag, "latest", head_end, "pause_steps", head_end-lag,
                          "fresh_heads", pauses, "caught_up_at", joined, flush=True)
                    return
                assert block[:4] == DEEP_STREAM and waiting
                assert int.from_bytes(block[88:92], "little") == waiting and asked == cursor
                data = unpack_burst(block, cursor, True)
                assert data is not None
                current, canonical, rows = data
                assert current["lamp"] == 0 and current["nonce"] == waiting
                assert current["sample"] >= sample and current["tick"] >= head
                waiting = 0
                if final:
                    assert received-issued < 120*MS, "late in-flight reply during retirement"
                    self.live.publish(current, cursor, issued)
                    print("CREDIT_INFLIGHT nonce", current["nonce"], "us", (received-issued)//1000, flush=True)
                    continue   # suffix includes everything after the same cursor
                self.alignment.append((current["sent"], issued, first_byte))
                elapsed = received-issued
                sensor = current["sent"]-current["sample"]
                gap = max(this_gap, read_at-poll_at)
                if elapsed > max_reply:
                    max_reply, last_tick = elapsed, current["tick"]
                max_read = max(max_read, read_at-issued)
                max_parse = max(max_parse, received-read_at)
                max_sensor = max(max_sensor, sensor)
                waits.append(elapsed)
                if elapsed >= 80*MS:
                    print("TELEMETRY_DELAY", current["nonce"], current["tick"],
                          "prev", head, "reply_ns", elapsed, "read_ns", read_at-issued,
                          "parser_ns", received-read_at, "poll_gap_ns", gap,
                          "guest_sample_send_ns", sensor, "pending_bytes", len(trace), flush=True)
                assert received-issued < 120*MS, ("late burst", current["nonce"], current["tick"],
                    "elapsed_ns", elapsed, "host_gap_ns", gap, "guest_age_ns", sensor)
                self.live.publish(current, cursor, issued)
                due = max(issued+13*MS, issued+(len(block)*S+BURST_BUDGET-1)//BURST_BUDGET)
                latest = max(latest, received-issued+current["sent"]-current["sample"])
                advanced = current["tick"] > head
                head, sample = current["tick"], current["sample"]
                bursts += 1
                if bursts == 1:
                    print("ACK first",head,"age_us",(received-issued)//1000,"bytes",traffic, flush=True)
                if not lag and cursor >= 6000:
                    lag = cursor
                    blocked = True
                if blocked:
                    if head-lag < 80:
                        pauses += int(advanced)
                        continue
                    blocked = False
                    head_end = head
                    assert pauses >= 4
                if quiet_at and not quiet_first:
                    # No credit was in flight during the consumer outage.
                    # The very first new credit obeys the usual deadline.
                    quiet_first = head
                    assert issued - quiet_at >= 320*MS and 60 <= head-quiet_head <= 120
                    print("CREDIT_RESUME through", quiet_head, "first", head,
                          "quiet_ns", issued-quiet_at, "reply_ns", elapsed, flush=True)
                # Repeat the delayed-history exercise across real model
                # questions. Only the contiguous cursor stops advancing.
                if joined and self.challenge > turn:
                    assert not since and self.challenge == turn + 2
                    turn, since, fresh = self.challenge, cursor, 0
                if since and not resume:
                    if head - since < 80:
                        fresh += int(advanced)
                        continue
                    resume = head
                    assert fresh >= 4 and 80 <= resume - since <= 110
                if self.delay_tail.is_set():
                    # Keep receiving validated live readings until the existing
                    # stop. Only the final record can complete this archive.
                    assert rejoined == [2, 4, 6] and not since and quiet_join
                    if not freeze:
                        freeze = cursor
                    assert cursor == freeze
                    advances += int(advanced)
                    continue
                self.append(rows)
                cursor = len(self.joints)
                if resume and cursor == head:
                    print("LIVE_REJOIN turn", turn, "through", since,
                          "held_ticks", resume - since, "fresh_heads", fresh,
                          "caught_up", head, flush=True)
                    rejoined.append(turn)
                    since = resume = fresh = 0
                if head_end and not joined and head == cursor:
                    joined = head
                if joined and not quiet_at and head == cursor and head >= 6600 and current['speed']:
                    assert not waiting and not final and head < 6900
                    quiet_head, quiet_at = head, received
                    due = max(due, quiet_at + 320*MS)
                elif quiet_first and not quiet_join and head == cursor:
                    quiet_join = head
                    assert quiet_join > quiet_first
                    print("CREDIT_CAUGHT_UP first", quiet_first, "joined", quiet_join,
                          "samples", quiet_join-quiet_head, flush=True)




def exact_grid(origin, stamps):
    # Rebuild independently from tick 1, not relative to the previous
    # sample. A late start, missing period, phase reset or duplicate loses.
    if not (origin > 0 and stamps):
        return False
    return all(origin + i * 4_000_000 <= stamp < origin + (i + 1) * 4_000_000
               for i, stamp in enumerate(stamps))


def grid_controls():
    epoch = 1234567
    assert exact_grid(epoch, [epoch, epoch+7999999, epoch+8000000])
    assert exact_grid(epoch, [epoch+3999999])
    cases = ([], [-1], [4000000], [0,8000000], [0,3999999],
             [0,0], [0,5000000,4500000], [10,4000010,12000000])
    for offsets in cases:
        assert not exact_grid(epoch,[epoch+x for x in offsets])
    print("GRID_CONTROLS positives=2 refusals=8",flush=True)


def release_report(tap, log, origin, bins, missed):
    arms = re.findall(rb"\[ONBOARD\] armed=(\d+) ctrl=1 model=2 stop=(\d+)", log)
    assert len(arms)==1 and int(arms[0][0])==origin
    counters = re.findall(rb"\[ONBOARD\] release=(\[[0-9, ]+\])",log)
    assert len(counters) == 1
    counter = json.loads(counters[0])
    times = [tap.joints[i][0] for i in range(1,len(bins)+1)]
    due = [origin + (b+1)*4*MS for b in [-1]+bins[:-1]]
    latency = [t-d for t,d in zip(times,due)]
    assert min(latency)>=0 and max(latency)==counter[12]
    assert due[latency.index(max(latency))]-origin==counter[13]
    assert sum(x//4000000 for x in latency)==missed
    ordered = sorted(latency)
    gaps = [b-a for a,b in zip(times,times[1:])]
    assert min(gaps)>0
    exact = exact_grid(origin,times)
    assert exact == (missed==0 and max(latency)<4000000)
    tap.zero_grid = exact
    # Publish every original release timestamp after retirement. A separate
    # reader can rebuild every slot without consulting the aggregate counters.
    import base64
    import zlib
    raw = struct.pack("<%dQ" % (1+len(times)), origin, *times)
    encoded = base64.b64encode(zlib.compress(raw, 9)).decode("ascii")
    print("GRID_TRACE",len(times),len(encoded),hashlib.sha256(raw).hexdigest(),flush=True)
    for k in range(0,len(encoded),1800):
        print("GRID_CHUNK",k,encoded[k:k+1800],flush=True)
    print("GRID_RELEASE samples",len(times),"first_ns",latency[0],
          "elapsed_ns",times[-1]-origin,"p95_ns",ordered[len(times)*95//100],
          "p99_ns",ordered[len(times)*99//100],"max_ns",max(latency),
          "interval_ns",max(gaps),"valid",int(exact),flush=True)


def audit(run, tap):
    tap.check()
    log = (run/"serial.log").read_bytes()
    rows = re.findall(rb"\[ONBOARD\] ticks=(\d+) start=(\d+) last=(\d+) skipped=(\d+) holds=(\d+) moving=(\d+) over20=(\d+)", log)
    assert len(rows) == 1
    n, first, final, missed, holds, moving, over = map(int, rows[0])
    joints = tap.joints
    assert len(joints) == n == tap.final and (first,final) == (joints[1][0],joints[n][0])
    events = collections.defaultdict(list)
    for kind, data in parse((run/"vision.bin").read_bytes()):
        events[kind].append(data)
    origin, period, ttl, w, h, lab = events["A"][0]
    assert lab == 1 and period == 33333333 and ttl == 90*MS
    bins = [(joints[t][0]-origin)//(4*MS) for t in range(1,n+1)]
    assert bins == sorted(set(bins)) and bins[0] >= 0 and bins[-1]+1-n == missed
    gaps = collections.Counter(new-old-1 for old,new in zip([-1]+bins, bins))
    assert sum(length*times for length,times in gaps.items()) == missed
    print("SLOTS measured", n, "scheduled", bins[-1]+1, "missed", missed,
          "max_consecutive", max(gaps), "duplicates=0", flush=True)
    release_report(tap,log,origin,bins,missed)
    tap.dispatch.summarize(tap.alignment, origin, joints, bins)
    stamp = age = 0
    for seq, exposure, digest, source, u in events["C"]:
        measured, position, v = joints[source]
        assert origin <= measured <= exposure <= measured+40*MS and stamp < measured
        assert u == position
        age = max(age, exposure-measured)
        stamp = measured
    changes = {}
    for row in events["R"]:
        tick = row[11]
        assert tick not in changes and joints[tick] == (row[12], row[13], signed(row[16]))
        if tick > 1:
            assert joints[tick-1][2] == signed(row[14])
        changes[tick] = row[9], row[10], row[2]
    assert 1 in changes
    count = expired = blind = blocked = unknown = slowed = 0
    distance = long = 0
    for tick in range(1,n+1):
        if tick in changes:
            cap, why, provenance = changes[tick]
        sample, u, v = joints[tick]
        assert abs(v) <= cap and (not v or why in (1,2,8)), (tick, v, cap, why)
        if cap:
            assert provenance and 0 <= sample-provenance < ttl
        expired += why in (6,7)
        blind += why == 5
        blocked += why == 3
        unknown += why == 4
        slowed += why == 2 and abs(v) == 48
        count += v != 0
        if tick > 1:
            distance += abs(u-joints[tick-1][1])
            long += sample-joints[tick-1][0] > 20*MS
    assert count == moving and long == over, (count, moving, long, over)
    assert min(expired, blind, blocked, unknown, slowed) > 0
    for start, end, reason in ((320,335,6),(400,412,5),(500,513,6)):
        low, high = origin+start*period, origin+end*period
        trip = next(r[11] for r in events["R"] if low <= r[12] < high and r[10] == reason)
        assert all(not v for i,(at,u,v) in joints.items() if low<=at<high and (i>=trip or at>=low+ttl))
    print("AUDIT images",len(events["C"]),"max_sensor_age_ns",age,"releases",n,
          "moving", count, "distance_um",distance,"expired",expired,"blind",blind,
          "blocked",blocked,"unknown",unknown,"side_limit",slowed,"cap_violations=0",flush=True)


def signed(n):
    return n-(1<<64) if n >= 1<<63 else n
