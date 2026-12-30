"""Synthetic producer, transport and three-clock checks. No real-time verdict."""
from itertools import product
from pathlib import Path
import importlib.util
import os
import sys
import unittest

sp = importlib.util.spec_from_file_location(
    "paired_markers", Path(__file__).with_name("paired_markers.py"))
pm = importlib.util.module_from_spec(sp)
sys.modules["paired_markers"] = pm
sp.loader.exec_module(pm)


def measure(rows):
    rows = tuple(rows)
    slots = tuple(range(len(rows)))
    t = pm.Transitions(149, slots)
    guest = []
    for i, (g, m, r) in enumerate(rows):
        base = 100_000_000_000 + i*60_000_000_000
        guest.append((i, base + g[0], base + g[1]))
        t.sample(pm.Sample(i*32, base+m[0], base+m[0], base+r[0], base+r[0]))
        t.sample(pm.Sample((i+1)*32, base+m[1], base+m[1], base+r[1], base+r[1]))
    return t.finish(b"".join(t.frames), tuple(guest))


class Joint(unittest.TestCase):
    def test_pairwise_false_compatibility(self):
        z, a, wide = (0, 0), (1, 1), (-2, 3)
        c = measure(((z,a,wide), (wide,z,a), (a,wide,z)))
        bands = [(f.offset_lower_ns, f.offset_upper_ns)
                 for f in (c.guest_mono, c.guest_raw, c.mono_raw)]
        self.assertEqual(bands, [(1,1), (-1,-1), (1,1)])
        self.assertTrue(c.phase_conflict and c.disagreement)
        self.assertFalse(measure(((z,a,wide), (wide,z,a), (a,wide,(3,3)))).disagreement)
        print("TRIANGLE nonempty=3 offsets=1,-1,1 inconsistent=1")

    def test_exact_small_oracle(self):
        # Enumerate real triples on the tiny integer grid, then intersect
        # concrete witnesses. Endpoints are integral, so an extremal valid
        # triple for these difference constraints also has integer offsets.
        points = list(product(((0, 0), (1, 1), (-2, 3)), repeat=3))
        possible = {}
        for p in points:
            possible[p] = {(m-g, r-g) for g, m, r in
                           product(*(range(a,b+1) for a,b in p))}
        conflicts = bad = total = 0
        for p, q, r in product(points, repeat=3):
            c = measure((p, q, r))
            failed = not bool(possible[p] & possible[q] & possible[r])
            self.assertEqual(c.disagreement, failed, (p, q, r))
            if failed and all(v.excluded_ns == 0 for v in
                              (c.guest_mono, c.guest_raw, c.mono_raw)):
                conflicts += 1
            bad += failed
            total += 1
        self.assertEqual(total, 19683)
        self.assertGreater(conflicts, 0)
        self.assertGreater(total, bad)
        print(f"THREE_CLOCK candidates={total} vetoed={bad} missed_by_pairwise={conflicts}")

    def test_all_adjacent_pairs_compatible(self):
        # Delays in [0, 250 us]. Arrival time only bounds the transmission.
        def row(i):
            a = i*125_000
            return (0,0), (a-250_000,a), (a-250_000,a)
        c = measure(row(i) for i in range(31))
        self.assertTrue(c.disagreement)
        self.assertEqual(c.guest_mono.excluded_ns, 3_500_000)
        self.assertEqual(c.guest_raw.excluded_ns, 3_500_000)
        self.assertEqual(c.mono_raw.excluded_ns, 0)
        self.assertEqual(c.guest_mono.pairs,465)
        for i in range(29):
            self.assertFalse(measure(row(i+k) for k in range(3)).disagreement)
        print("ALL_PAIRS observations=31 pairs=465 local_pass=29 exclusion_ns=3500000")

    def test_raw_slope_does_not_identify_cause(self):
        # 0.2 ppm * 1800 s = 360 us. In the most favorable case 250 us
        # of that total is bracket width. A common RAW phase still fails.
        c = measure(((0,0),(-250000,0),(i*12000-250000,i*12000)) for i in range(31))
        self.assertEqual(c.guest_mono.excluded_ns, 0)
        self.assertEqual(c.guest_raw.excluded_ns, 110000)
        self.assertTrue(c.disagreement)
        d = measure(((0,0),(0,0),(0,0 if i != 30 else 1000000)) for i in range(31))
        self.assertFalse(d.disagreement)
        e = measure(((0,0),(0,0),((1000000,1000000) if i == 30 else (0,0))) for i in range(31))
        self.assertTrue(e.disagreement)
        self.assertEqual(e.guest_raw.excluded_ns, 1000000)
        print("CLOCK_SLOPE total_ns=360000 uncertainty_ns=250000 exclusion_ns=110000")

    def test_31_boundaries_from_compiled_rust(self):
        mode = "optimized" if sys.flags.optimize else "checked"
        wire = (Path(os.environ["CARGO_TARGET_DIR"])/("captured-"+mode)).read_bytes()
        slots = tuple(i*60000 for i in range(31))
        self.assertEqual(wire, b"".join(pm.plan(73821, slots)))
        self.assertEqual(len(wire),992)
        for i in range(31):
            broken = wire[:i*32] + wire[(i+1)*32:]
            doubled = wire[:i*32] + wire[i*32:i*32+32] + wire[i*32:]
            noisy = bytearray(wire)
            noisy[32*i+20] ^= 1
            for changed in (broken,doubled,bytes(noisy)):
                with self.assertRaises(ValueError):
                    self.replay(slots,changed)
        good = self.replay(slots,wire)
        self.assertFalse(good.disagreement)
        self.assertEqual(good.guest_mono.pairs,465)
        print("RUST_WITNESS bytes=992 records=31 rejected=93 valid=1 reboot=0")

    def replay(self,slots,wire):
        t=pm.Transitions(73821,slots)
        guest=[]
        for i,s in enumerate(slots):
            n=40_000_000_000+s*1_000_000
            t.sample(pm.Sample(i*32,n-7,n-5,n-20,n-16))
            t.sample(pm.Sample((i+1)*32,n+7,n+9,n+10,n+20))
            guest.append((s,n,n))
        return t.finish(wire,tuple(guest))


if __name__ == "__main__":
    unittest.main(verbosity=2)
