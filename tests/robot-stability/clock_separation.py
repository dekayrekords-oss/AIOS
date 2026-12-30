"""Offline clock diagnostics, separate from the control-rate verdict.

G and M always use their original unit scale. Only test whether an affine
RAW clock (b*R+y) can share every event. A feasible b is a hypothesis, not
a calibration, a diagnosis of cause or permission to alter a deadline.
"""
from dataclasses import dataclass, replace
from fractions import Fraction as Q
from itertools import product
from pathlib import Path
from queue import Queue
from threading import Thread
import importlib.util
import os
import sys
import time
import unittest

sp = importlib.util.spec_from_file_location(
    "paired_markers", Path(__file__).with_name("paired_markers.py"))
pm = importlib.util.module_from_spec(sp)
sys.modules["paired_markers"] = pm
sp.loader.exec_module(pm)


def unpack(c, schedule):
    """Validate a completed Capture/Transitions value against a separate plan.

    The transport must still check the run tag, wire and ordinal binding.
    These numeric checks alone cannot authenticate timestamps or their source.
    """
    pm.plan(1, schedule)
    n = len(schedule)
    pm.require(type(c) is pm.Coverage and type(c.slots) is tuple and
               all(pm.number(i) for i in c.slots) and c.slots == schedule and
               pm.number(c.samples) and c.samples >= 2*n, "coverage")
    gm, gr, mr = c.guest_mono, c.guest_raw, c.mono_raw
    for z in (gm, gr, mr):
        pm.require(type(z) is pm.judge.Envelope and
                   all(type(x) is Q for x in (z.minimum_hz, z.maximum_hz)) and
                   all(type(x) is int for x in (z.offset_lower_ns, z.offset_upper_ns, z.pairs)) and
                   pm.judge.analyze(z.samples, n) == z and
                   all(pm.number(v) for row in z.samples for v in row), "envelope")
    rows = []
    for x, y, z in zip(gm.samples, gr.samples, mr.samples):
        pm.require(x[:3] == y[:3] and x[3:] == z[1:3] and y[3:] == z[3:], "split edge")
        rows.append(x[1:] + y[3:])
    return tuple(rows)


@dataclass(frozen=True)
class Scale:
    diagnostic: str
    band: tuple = ()

    def contains(self, b):
        pm.require(type(b) is Q and b > 0, "positive rational")
        return bool(self.band) and self.band[0] <= b <= self.band[1]


def projection(rows):
    # In M units require G+x, M and bR+y to intersect at every row.
    # With fixed b this is equivalent to three intervals for x, y, y-x.
    xl = max(m-h for g,h,m,n,r,s in rows)
    xh = min(n-g for g,h,m,n,r,s in rows)
    if xl > xh:
        return Scale("reference-inconsistent")
    lower, upper = Q(0), None
    # Eliminate y and y-x. Each lower endpoint must fit every upper
    # endpoint of its own band. The y band minus the y-x band must
    # also intersect [xl,xh]. Four constraints share one coefficient.
    for g,h,m,n,r,s in rows:
        for a,d,u,v,k,w in rows:
            limit = max(m-v, g-d, m-d-xh, g-v+xl)
            delta = s-k
            if delta > 0:
                lower = max(lower, Q(limit, delta))
            elif delta < 0:
                hi = Q(limit, delta)
                upper = hi if upper is None else min(upper, hi)
            elif limit > 0:
                return Scale("no-single-scale")
    # Strictly separated brackets on each axis guarantee finite bounds.
    pm.require(upper is not None and lower > 0, "unbounded")
    if lower > upper:
        return Scale("no-single-scale")
    kind = "unity-compatible" if lower <= 1 <= upper else "third-scale-only"
    return Scale(kind, (lower, upper))


def witness(rows, b):
    """Construct offsets and explicitly exhibit every common event."""
    pm.require(type(b) is Q and b > 0, "positive rational")
    xl = max(m-h for g,h,m,n,r,s in rows)
    yl = max(m-b*s for g,h,m,n,r,s in rows)
    zl = max(g-b*s for g,h,m,n,r,s in rows)
    zh = min(h-b*r for g,h,m,n,r,s in rows)
    x = max(xl, yl-zh)
    y = max(yl, x+zl)
    points = []
    for g,h,m,n,r,s in rows:
        t = max(g+x, m, b*r+y)
        pm.require(t <= min(h+x, n, b*s+y), "no witness")
        points.append(t)
    return x, y, tuple(points)


def separate(c, schedule):
    rows = unpack(c, schedule)
    z = projection(rows)
    pm.require(z.contains(Q(1)) == (not c.disagreement), "unit-rate contradiction")
    for b in z.band:
        witness(rows, b)
    return z


def grid(rows, b):
    # Small independent oracle only. At b=p/q all constraints become
    # difference constraints with integer endpoints in 1/q units. If
    # feasible, flooring common event times, x and y together preserves
    # every closed bound. Enumerate a single x; intersect y per event.
    p, q = b.numerator, b.denominator
    g,h,m,n,_,_ = rows[0]
    for x in range(q*(m-h), q*(n-g)+1):
        lows, highs = [], []
        for g,h,m,n,r,s in rows:
            lo = max(g*q+x, m*q)
            hi = min(h*q+x, n*q)
            if lo > hi:
                break
            lows.append(lo-s*p)
            highs.append(hi-r*p)
        else:
            if max(lows) <= min(highs):
                return True
    return False


def synthetic(rows):
    schedule = tuple(range(len(rows)))
    t = pm.Transitions(271, schedule)
    guest = []
    for i, (g,h,m,n,r,s) in enumerate(rows):
        t.sample(pm.Sample(i*32, m,m,r,r))
        t.sample(pm.Sample((i+1)*32, n,n,s,s))
        guest.append((i,g,h))
    return t.finish(b"".join(t.frames), tuple(guest))


def exact(*triples):
    return tuple((g,g,m,m,r,r) for g,m,r in triples)


class Diagnostics(unittest.TestCase):
    def test_exhaustive_shifted_grid(self):
        totals = [0,0,0]
        fits = 0
        for a in product(((0,0),(1,1),(-2,3)), repeat=9):
            rows = tuple(tuple(t+10+i*10 for pair in a[i*3:i*3+3] for t in pair)
                         for i in range(3))
            z = projection(rows)
            for j,b in enumerate((Q(9,10),Q(1),Q(11,10))):
                possible = grid(rows, b)
                self.assertEqual(possible, z.contains(b), (rows,b))
                totals[j] += int(possible)
            if z.band:
                fits += 1
                for edge in z.band:
                    witness(rows, edge)
                for outside in (z.band[0]-Q(1,1000), z.band[1]+Q(1,1000)):
                    with self.assertRaises(ValueError):
                        witness(rows, outside)
        self.assertEqual(totals, [5095,8643,5831])
        self.assertEqual(fits, 11669)
        print("GRID_3 rates=3 candidates=19683 checks=59049 feasible=11669 compatible=5095,8643,5831")

    def test_no_per_marker_offset(self):
        # RAW can be corrected to G exactly. M's 10 ns error cannot.
        slots = (0,1,2)
        for position in (0,1,2):
            rows = exact(*[(k*1000000,k*1000000+(10 if k==position else 0),k*950000)
                           for k in slots])
            c = synthetic(rows)
            self.assertTrue(c.disagreement)
            self.assertEqual(c.guest_mono.excluded_ns, 10)
            self.assertEqual(separate(c,slots), Scale("reference-inconsistent"))
            self.assertFalse(grid(rows,Q(20,19)))
            if position == 1:
                self.assertTrue(grid(rows[::2],Q(20,19)))
        print("FIXED_OFFSET exclusions=3 ns=10 endpoint_only_hidden=1")

    def test_scale_only_or_delayed(self):
        # 31 synthetic events, separated by 60 s in G and M. The two
        # arbitrary origins are deliberately nonzero.
        step = 60_000_000_000
        for sign in (1,-1):
            raw = step + sign*12000
            b = Q(step,raw)
            rows = exact(*[(7+step*i,77+step*i,605+raw*i) for i in range(31)])
            c = synthetic(rows)
            self.assertTrue(c.disagreement)
            self.assertEqual(c.guest_raw.excluded_ns,360000)
            self.assertEqual(separate(c,c.slots), Scale("third-scale-only",(b,b)))
            self.assertEqual(witness(rows,b)[:2],(70,77-605*b))
            for j in range(1,30):
                g,h,m,n,r,s = rows[j]
                changed = rows[:j]+((g,h,m,n,r+5000,s+5000),)+rows[j+1:]
                d = synthetic(changed)
                self.assertTrue(d.disagreement)
                self.assertEqual(separate(d,d.slots),Scale("no-single-scale"))
            self.assertTrue(c.disagreement)
        print("THIRD_ONLY coherent=2 disturbed=58 delay_ns=5000 promoted=0")

    def test_interval_uncertainty_no_rounding(self):
        base = pm.MAX-40000000
        triples = [(base+10000000*i, 10000000*i+10, 10000001*i+200) for i in range(4)]
        rows = exact(*triples)
        c = synthetic(rows)
        rate = Q(10000000,10000001)
        self.assertEqual(separate(c,c.slots).band,(rate,rate))
        self.assertTrue(c.disagreement)
        relaxed = tuple((g,h,m,n,r-3,s+3) for g,h,m,n,r,s in rows)
        d = synthetic(relaxed)
        z = separate(d,d.slots)
        self.assertEqual(z.diagnostic, "unity-compatible")
        self.assertEqual(z.band,(Q(30000000,30000009), Q(30000000,29999997)))
        self.assertFalse(d.disagreement)
        for bad in (0,1,True,1.0,Q(0),Q(-3)):
            with self.assertRaises(ValueError):
                z.contains(bad)

    def test_intersection_not_three_independent_pairs(self):
        a = ((10,10,11,11,8,13),(18,23,20,20,21,21),(31,31,28,33,30,30))
        c = synthetic(a)
        self.assertTrue(c.disagreement and c.phase_conflict)
        self.assertFalse(any(z.excluded_ns for z in (c.guest_mono,c.guest_raw,c.mono_raw)))
        self.assertFalse(separate(c,c.slots).contains(Q(1)))
        with self.assertRaises(ValueError):
            witness(a,Q(1))

    def test_corrupt_or_spliced_tuple(self):
        a = synthetic(exact((0,0,0),(1,1,1),(4,4,4)))
        b = synthetic(exact((0,0,0),(1,2,3),(4,4,4)))
        strict = a.guest_mono
        fault = ((0,-1,0,0,0),)+strict.samples[1:]
        bad = [None, replace(a,slots=(0,True,2)),replace(a,slots=[0,1,2]),
               replace(a,samples=True),replace(a,samples=5),
               replace(a,guest_mono=None),replace(a,guest_mono=b.guest_mono),
               replace(a,guest_raw=b.guest_raw),replace(a,mono_raw=b.mono_raw),
               replace(a,guest_mono=pm.judge.analyze(fault,3))]
        for args in (dict(samples=strict.samples[:2]),dict(samples=strict.samples[::-1]),
                     dict(minimum_hz=1000),dict(maximum_hz=Q(999)),dict(pairs=3.0),
                     dict(offset_lower_ns=False),dict(offset_upper_ns=7)):
            bad.append(replace(a,guest_mono=replace(strict,**args)))
        for value in bad:
            with self.assertRaises(ValueError):
                separate(value,a.slots)
        for plan in ([0,1,2],(0,True,2),(0,1,3),(0,1,2,3)):
            with self.assertRaises(ValueError):
                separate(a,plan)
        print("BROKEN_INPUT values=17 schedules=4")

    def test_full_capacity(self):
        c = synthetic(exact(*[(i,i+100,5+2*i) for i in range(128)]))
        self.assertEqual(separate(c,c.slots).band,(Q(1,2),Q(1,2)))
        self.assertTrue(c.disagreement)
        with self.assertRaises(ValueError):
            separate(c,tuple(range(129)))

    def test_threaded_compiled_packets(self):
        # Hosted transport test only. Use one host monotonic clock both as
        # the writer stand-in and for the reader; RAW is read separately.
        # Handshake before each write so no two transitions may coalesce.
        folder = Path(os.environ["CARGO_TARGET_DIR"])
        mode = "optimized" if sys.flags.optimize else "checked"
        packets = (folder/("captured-"+mode)).read_bytes()
        slots = tuple(i*60000 for i in range(31))
        self.assertEqual(packets,b"".join(pm.plan(73821,slots)))
        f = folder/("triad-"+mode+".bin")
        permits, complete = Queue(), Queue()
        with f.open("xb",buffering=0) as writer:
            cap = pm.Capture(f,pm.identity(os.fstat(writer.fileno())),73821,slots)

            def publish():
                try:
                    for j,slot in enumerate(slots):
                        key = permits.get(timeout=5)
                        if key is None:
                            return
                        pm.require(j==key,"wrong marker")
                        packet = packets[32*j:32*j+32]
                        first = time.monotonic_ns()
                        n = writer.write(packet)
                        last = time.monotonic_ns()
                        pm.require(n==32,"short")
                        complete.put((slot,first,last))
                except BaseException as exc:
                    complete.put(exc)

            guest = []
            worker = Thread(target=publish)
            try:
                worker.start()
                for j,slot in enumerate(slots):
                    cap.poll()
                    permits.put(j)
                    row = complete.get(timeout=6)
                    if isinstance(row,BaseException):
                        raise row
                    cap.poll()
                    self.assertEqual(slot,row[0])
                    guest.append(row)
                c = cap.finish(tuple(guest))
            finally:
                permits.put(None)
                if worker.ident is not None:
                    worker.join(timeout=6)
                cap.close()
            self.assertFalse(worker.is_alive())
        self.assertEqual(f.read_bytes(),packets)
        self.assertEqual((c.samples,c.guest_mono.pairs,c.guest_mono.excluded_ns),(65,465,0))
        rows = unpack(c,slots)
        self.assertTrue(all(m<=g<=h<=n for g,h,m,n,r,s in rows))
        z = separate(c,slots)
        for i,row in enumerate(rows):
            print("TRIAD_EDGE",i,*row)
        print("TRIAD_REPLAY",mode,len(rows),c.samples,z.diagnostic,
              int(c.disagreement),*(str(b) for b in z.band))


if __name__ == "__main__":
    unittest.main(verbosity=2)
