"""Host-only dual-clock brackets. This does not change guest deadlines.

Observe a dedicated, empty, append-only witness file, never the ordinary
mixed serial console. The caller provides the run tag, event sequence,
descriptor identity and guest brackets independently. A clock reading
taken after a notification alone cannot bracket an earlier transition.
A sealed sample is evidence about that snapshot only. No claims about
writer authentication, clock origin, the cause of delay or robot safety.
"""
from dataclasses import dataclass
import importlib.util
import os
from pathlib import Path
import stat
import struct
import sys
import time
import unittest
import zlib

# Resolve the reviewed judge by its exact adjacent path under python -I.
_spec = importlib.util.spec_from_file_location(
    "servo_clock", Path(__file__).with_name("servo_clock.py"))
judge = importlib.util.module_from_spec(_spec)
sys.modules["servo_clock"] = judge
_spec.loader.exec_module(judge)

BODY = struct.Struct("<4sQIIQ")
CRC = struct.Struct("<I")
WIDTH = BODY.size + CRC.size
MAX = 2**63 - 1
CAP = 128


def require(ok, why):
    if not ok:
        raise ValueError(why)


def number(n):
    return type(n) is int and 0 <= n <= MAX


def plan(tag, slots):
    require(number(tag) and tag > 0 and type(slots) is tuple and
            3 <= len(slots) <= CAP, "schedule")
    require(all(number(n) for n in slots) and
            all(a < b for a, b in zip(slots, slots[1:])), "slot order")
    return tuple(frame(tag, i, len(slots), n) for i, n in enumerate(slots))


def frame(tag, index, count, tick):
    b = BODY.pack(b"MW01", tag, index, count, tick)
    return b + CRC.pack(zlib.crc32(b))


@dataclass(frozen=True)
class Sample:
    size: int
    mono_lo: int
    mono_hi: int
    raw_lo: int
    raw_hi: int

    def check(self, old):
        require(all(number(n) for n in (self.size, self.mono_lo, self.mono_hi,
                                         self.raw_lo, self.raw_hi)), "sample type")
        require(self.mono_lo <= self.mono_hi and self.raw_lo <= self.raw_hi,
                "negative bracket")
        if old is not None:
            require(old.size <= self.size and old.mono_hi <= self.mono_lo and
                    old.raw_hi <= self.raw_lo, "regression")


@dataclass(frozen=True)
class Coverage:
    slots: tuple
    guest_mono: judge.Envelope
    guest_raw: judge.Envelope
    mono_raw: judge.Envelope
    samples: int

    @property
    def disagreement(self):
        # Incompatible with a common origin-adjusted unit rate anywhere.
        # Passing this negative test is NOT proof of a timing bound.
        # G, M, R origins must coexist. The difference of the raw and
        # monotonic offsets must intersect the raw-minus-monotonic band.
        # Nonempty individual bands alone are necessary but insufficient.
        return any(z.excluded_ns != 0 for z in
                   (self.guest_mono, self.guest_raw, self.mono_raw)) or self.phase_conflict

    @property
    def phase_conflict(self):
        gm, gr, mr = self.guest_mono, self.guest_raw, self.mono_raw
        lower = max(mr.offset_lower_ns, gr.offset_lower_ns - gm.offset_upper_ns)
        upper = min(mr.offset_upper_ns, gr.offset_upper_ns - gm.offset_lower_ns)
        return lower > upper


class Transitions:
    """O(1) per poll, bounded by the declared marker count in memory."""
    def __init__(self, tag, slots):
        self.frames = plan(tag, slots)
        self.slots = slots
        self.previous = None
        self.seen = []
        self.closed = False
        self.samples = 0

    def sample(self, point):
        require(not self.closed, "retired")
        self.closed = True  # permanently poison the stream on any failed poll
        require(type(point) is Sample and self.samples < MAX, "sample")
        last = self.previous
        point.check(last)
        if last is None:
            require(point.size == 0, "preexisting data")
        elif point.size != last.size:
            i = len(self.seen)
            require(i < len(self.frames) and point.size == (i+1)*WIDTH,
                    "partial or coalesced event")
            edge = (last.mono_lo, point.mono_hi, last.raw_lo, point.raw_hi)
            if i:
                prev = self.seen[-1]
                require(prev[1] < edge[0] and prev[3] < edge[2], "ambiguous")
            self.seen.append(edge)
        self.previous = point
        self.samples += 1
        self.closed = False

    def finish(self, payload, guest):
        require(not self.closed, "retired")
        self.closed = True
        count = len(self.slots)
        require(len(self.seen) == count and type(payload) is bytes and
                payload == b"".join(self.frames), "transcript")
        require(type(guest) is tuple and len(guest) == count, "guest count")
        gm, gr, mr = [], [], []
        for i, (row, edge) in enumerate(zip(guest, self.seen)):
            require(type(row) is tuple and len(row) == 3 and all(number(v) for v in row)
                    and row[0] == self.slots[i], "guest ID")
            _, a, b = row
            x, y, u, v = edge
            gm.append((i, a, b, x, y))
            gr.append((i, a, b, u, v))
            mr.append((i, x, y, u, v))
        return Coverage(self.slots, judge.analyze(tuple(gm), count),
                        judge.analyze(tuple(gr), count), judge.analyze(tuple(mr), count),
                        self.samples)


def identity(info):
    require(stat.S_ISREG(info.st_mode) and stat.S_IMODE(info.st_mode) == 0o600
            and info.st_nlink == 1 and info.st_uid == os.getuid(), "witness mode")
    return info.st_dev, info.st_ino


class Capture:
    """Read from the already opened file. Never follow a replacement pathname."""
    def __init__(self, path, expected, tag, slots):
        require(type(expected) is tuple and len(expected) == 2 and
                all(number(v) for v in expected), "file identity")
        self.trace = Transitions(tag, slots)
        self.path, self.expected = path, expected
        require(identity(os.lstat(path)) == expected, "opening identity")
        self.fd = os.open(path, os.O_NOFOLLOW | os.O_NONBLOCK | os.O_RDONLY)
        try:
            self.poll()
        except BaseException:
            self.close()
            raise

    def close(self):
        if self.fd is not None:
            fd, self.fd = self.fd, None
            os.close(fd)

    def poll(self):
        require(self.fd is not None, "closed")
        try:
            # Both host readings surround the same file-size observation.
            # The caller samples twice between edges to separate brackets.
            a = time.clock_gettime_ns(time.CLOCK_MONOTONIC_RAW)
            u = time.monotonic_ns()
            info = os.fstat(self.fd)
            v = time.monotonic_ns()
            b = time.clock_gettime_ns(time.CLOCK_MONOTONIC_RAW)
            require(identity(info) == self.expected == identity(os.lstat(self.path)), "replaced")
            self.trace.sample(Sample(info.st_size, u, v, a, b))
        except BaseException:
            self.close()
            raise

    def finish(self, guest):
        require(self.fd is not None, "closed")
        try:
            self.poll()
            head = os.fstat(self.fd)
            raw = os.pread(self.fd, len(self.trace.frames)*WIDTH+1, 0)
            self.poll()
            tail = os.fstat(self.fd)
            require((head.st_size, head.st_ctime_ns, head.st_mtime_ns) ==
                    (len(raw), tail.st_ctime_ns, tail.st_mtime_ns), "changed during read")
            return self.trace.finish(raw, guest)
        finally:
            self.close()


def observed(mono, raw, guest):
    axis = tuple(range(len(mono)))
    t = Transitions(11, axis)
    for i, (m, r) in enumerate(zip(mono, raw)):
        t.sample(Sample(i*WIDTH, m, m, r, r))
        t.sample(Sample((i+1)*WIDTH, m, m, r, r))
    return t.finish(b"".join(t.frames), tuple((i, n, n) for i, n in enumerate(guest)))


def prepared():
    t = Transitions(123, (0, 1, 2))
    for i in range(6):
        t.sample(Sample((i+1)//2*WIDTH, i, i, i+9, i+9))
    return t


class PairTests(unittest.TestCase):
    def test_endpoint_alias(self):
        aligned = (0, 500_000, 1_000_000)
        bump = (0, 499_900, 1_000_000)
        c = observed(aligned, bump, aligned)
        self.assertEqual(c.guest_mono.excluded_ns, 0)
        self.assertEqual(c.guest_raw.excluded_ns, 100)
        self.assertEqual(c.mono_raw.excluded_ns, 100)
        self.assertTrue(c.disagreement)
        self.assertEqual(c.guest_raw.diagnosis, "variable-rate-or-inconsistent")
        self.assertFalse(observed(aligned, aligned, aligned).disagreement)
        print("PAIR_COUNTEREXAMPLE endpoint_ns=0 interior_ns=100")

    def test_every_interior_position_and_direction(self):
        keys = tuple(range(0, 1_800_001, 30_000))
        exact = tuple(x*1_000_000 for x in keys)
        for axis in range(3):
            for j in range(1, len(keys)-1):
                for late in (-1_000_001, -1, 1, 1_000_001):
                    clocks = [exact]*3
                    clocks[axis] = (*exact[:j], exact[j]+late, *exact[j+1:])
                    c = observed(*clocks)
                    self.assertTrue(c.disagreement)
                    domains = (c.guest_raw, c.guest_mono, c.mono_raw)
                    self.assertEqual([r.excluded_ns for r in domains],
                                     [0 if p == axis else abs(late) for p in range(3)])
        print("PAIR_INTERIOR slots=1800000 markers=61 axes=3 positions=59 shifts=4 refusals=708")

    def test_prior_result_stays_open_without_raw_witness(self):
        previous = judge.analyze(judge.DENSE, 3)
        self.assertEqual(previous.excluded_ns, 334484)
        self.assertEqual(previous.diagnosis, "nominal-excluded")
        t = Transitions(1, (0, 56, 80))
        with self.assertRaises(ValueError):
            t.sample(Sample(0, 10, 11, None, None))
        self.assertTrue(t.closed)
        print("PAIR_PRIOR excluded_ns=334484 simultaneous_raw=absent regrade=forbidden")

    def test_plan_bounds(self):
        for tag, slots in [(True,(0,1,2)),(0,(0,1,2)),(1,(0,1)),(1,[0,1,2]),
                           (1,(0,2,1)),(1,(0,1,1)),(1,(0,True,2)),(2,(0,-1,9)),
                           (2,(1,4,MAX+1)),(1,tuple(range(129)))]:
            with self.assertRaises(ValueError):
                Transitions(tag, slots)
        self.assertEqual(len(plan(MAX, tuple(range(CAP)))), CAP)

    def test_exact_record_before_any_acceptance(self):
        g = ((0,1,1),(1,3,3),(2,5,5))
        data = b"".join(prepared().frames)
        self.assertFalse(prepared().finish(data,g).disagreement)
        controls = [data[:i] for i in range(len(data))]
        controls += [data[:i]+bytes([data[i]^1])+data[i+1:] for i in range(len(data))]
        controls += [data+b"x", data[1:]+b"\0", b"".join(plan(124,(0,1,2))),
                     data[WIDTH:2*WIDTH]+data[:WIDTH]+data[2*WIDTH:],
                     data[:WIDTH]+data[:WIDTH]+data[2*WIDTH:],
                     data[:WIDTH]+frame(123,1,3,9)+data[2*WIDTH:]]
        for raw in controls:
            t = prepared()
            with self.assertRaises(ValueError):
                t.finish(raw,g)
            with self.assertRaises(ValueError):
                t.finish(data,g)
        self.assertEqual(len(controls), 198)
        print("PAIR_BYTES length=96 rejected=198 accepted=1")

    def test_faults_permanently_poison(self):
        for fault in (Sample(3,3,5,3,5),Sample(WIDTH*2,3,5,3,5),Sample(0,0,5,3,5),
                      Sample(0,3,5,1,5),Sample(0,6,5,4,5),Sample(0,4,5,6,5),
                      Sample(False,4,5,6,8),Sample(0,3,4,-1,4),Sample(0,4,5,6,MAX+1)):
            t = Transitions(2,(0,1,2))
            t.sample(Sample(0,1,2,1,2))
            with self.assertRaises(ValueError):
                t.sample(fault)
            with self.assertRaises(ValueError):
                t.sample(Sample(WIDTH,20,21,20,21))
        t = Transitions(2,(0,1,2))
        with self.assertRaises(ValueError):
            t.sample(Sample(WIDTH,0,1,1,2))

    def test_adjacent_uncertain_edges_need_separation(self):
        for next_size in (0,WIDTH*2):
            t = Transitions(2,(0,1,2))
            t.sample(Sample(0,1,2,2,3))
            t.sample(Sample(WIDTH,3,4,4,5))
            with self.assertRaises(ValueError):
                t.sample(Sample(next_size,5,6,6,7))
        t = prepared()
        with self.assertRaises(ValueError):
            t.sample(Sample(4*WIDTH,30,31,32,33))

    def test_missing_duplicate_reversed_or_wrong_guest(self):
        a = ((0,0,1),(1,2,3),(2,4,5))
        rejected = [a[:-1],a+(a[-1],),list(a),(a[0],a[0],a[2]),
                    (a[0],(1,1,3),a[2]),(a[0],(1,4,3),a[2]),
                    (a[0],(1,2,True),a[2]),(a[0],(31,2,3),a[2])]
        for bad in rejected:
            t = prepared()
            with self.assertRaises(ValueError):
                t.finish(b"".join(t.frames), bad)
            self.assertTrue(t.closed)
        t = Transitions(123,(0,1,2))
        with self.assertRaises(ValueError):
            t.finish(b"".join(t.frames), a)

    def test_live_regular_file_in_real_dual_clocks(self):
        # No VM or sleeping timer. The producer below wraps only its private
        # write in host monotonic brackets, which stand in for guest stamps.
        directory = Path(os.environ["CARGO_TARGET_DIR"])
        f = directory / ("paired-%d.bin" % sys.flags.optimize)
        axis = tuple(range(0, 1_800_001, 30_000))
        packets = plan(8109, axis)
        guest = []
        with f.open("xb",buffering=0) as writer:
            identity0 = identity(os.fstat(writer.fileno()))
            with self.assertRaises(ValueError):
                Capture(f, (identity0[0],identity0[1]+1),8109,axis)
            cap = Capture(f,identity0,8109,axis)
            try:
                for n, packet in zip(axis, packets):
                    cap.poll()
                    a = time.monotonic_ns()
                    wrote = writer.write(packet)
                    b = time.monotonic_ns()
                    self.assertEqual(wrote, WIDTH)
                    guest.append((n,a,b))
                    cap.poll()
            except BaseException:
                cap.close()
                raise
        c = cap.finish(tuple(guest))
        self.assertIsNone(cap.fd)
        self.assertEqual((c.slots,c.samples,c.guest_mono.pairs), (axis,125,1830))
        self.assertEqual(c.guest_mono.excluded_ns,0)
        self.assertEqual(f.read_bytes(),b"".join(packets))
        for x in (c.guest_mono,c.guest_raw,c.mono_raw):
            self.assertEqual(x.pairs,1830)
        with self.assertRaises(ValueError):
            cap.poll()
        print("PAIR_LIVE inputs=61 samples=125 pairs=1830 host_mono_excluded=0 raw_excluded=%d "
              "guest=0 hardware=0" % c.guest_raw.excluded_ns)

    def test_actual_coalesced_file_is_rejected(self):
        f = Path(os.environ["CARGO_TARGET_DIR"]) / ("coalesced-%d.bin" % sys.flags.optimize)
        with f.open("xb",buffering=0) as writer:
            tag = identity(os.fstat(writer.fileno()))
            cap = Capture(f, tag, 47, (0,1,2))
            writer.write(b"".join(plan(47,(0,1,2))[:2]))
            with self.assertRaises(ValueError):
                cap.poll()
            self.assertIsNone(cap.fd)
            with self.assertRaises(ValueError):
                Capture(f,tag,47,(0,1,2))


if __name__ == "__main__":
    unittest.main(verbosity=2)
