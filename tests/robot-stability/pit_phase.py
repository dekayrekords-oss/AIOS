"""Read-only PIT calibration diagnostics. Never produces a timing verdict.

Each case has a header (duration, prior, elapsed counts, saved lower/upper
bounds, selected CPU frequency, three host windows, three guest windows).
257 rows follow (ordinal, pre, post, modulo down-count). All origins removed.
Only differences survive. Times in headers are ns, latches in CPU cycles.
The simulation uses the integral PIT rate in QEMU 10.2.1 include/hw/timer/i8254.h.
"""
from fractions import Fraction
from hashlib import sha256
from itertools import combinations
from math import ceil, floor
from pathlib import Path
import unittest

PIT = 1193182
PIN = "c9a49b0dc070bc1ecb5abe936d53e35ac6b2091fe223ead2ad04b3e39bed9212"


def need(ok):
    if not ok:
        raise ValueError("inconsistent calibration")


def cases(data):
    need(len(data) < 64000 and data.endswith(b"\n"))
    lines = data.split(b"\n")[:-1]
    need(len(lines) == 3 * 258)

    def decimal(s):
        need(1 <= len(s) <= 16 and s.isdigit() and str(int(s)).encode() == s)
        return int(s)

    rows = [tuple(map(decimal, line.split(b"\t"))) for line in lines]
    result = []
    for n, seconds in enumerate((300, 600, 1800)):
        h = rows[258*n]
        group = rows[258*n+1:258*(n+1)]
        need(len(h) == 18 and h[0] == seconds and all(len(t) == 4 for t in group))
        need(h[6] == h[12] == 0 and group[0][1] == 1 and group[0][3] == 0)
        result.append((h, group))
    return result


def unwrap(prior, rows):
    need(100_000_000 <= prior <= 10_000_000_000 and len(rows) == 257)
    samples = []
    ticks = wraps = 0
    for i, (idx, a, b, down) in enumerate(rows):
        need(i == idx and 0 <= down < 65536 and a > 0 and 0 < b-a <= prior//1000)
        if i:
            need(a-last_b >= prior*32//1000 and b-last_a <= prior*48//1000)
            delta = (last-down) % 65536
            need(delta > 1)
            need((a-last_b)*PIT*200 <= (delta+1)*prior*201)
            need((b-last_a)*PIT*200 >= (delta-1)*prior*199)
            # If even the longest possible interval at the slowest admissible
            # counter frequency cannot span a full wrap, the lift is unique.
            need((b-last_a)*PIT*200 < 65535*prior*199)
            ticks += delta
            wraps += int(down > last)
        last_a, last_b, last = a, b, down
        samples.append((a, b, ticks))
    need(8*PIT <= ticks <= 11*PIT)
    return samples, wraps


def bounds(samples, legacy=False):
    # Each count t is floor(PIT*u/f + phase) for some cycle u in [a,b].
    # All samples must share ONE phase. Intersect [t*f-PIT*b, (t+1)*f-PIT*a)
    # for every t. Eliminating phase gives these open bounds, with no rounding.
    low, high = 0, 10**11
    left = right = None
    for i, j in combinations(range(len(samples)), 2):
        if legacy and i >= 16 and j != i+1:
            continue
        a, b, t = samples[i]
        x, y, z = samples[j]
        delta = z-t
        need(delta > 1 and x >= b)
        if (x-b)*PIT > low*(delta+1):
            low = Fraction((x-b)*PIT, delta+1)
            left = (i, j)
        if (y-a)*PIT < high*(delta-1):
            high = Fraction((y-a)*PIT, delta-1)
            right = (i, j)
    need(left is not None and right is not None and low < high)
    return low, high, left, right


def feasible(samples, f):
    # Independent phase-space predicate, O(n) at any rational frequency.
    return max(t*f-b*PIT for a, b, t in samples) < min((t+1)*f-a*PIT for a, b, t in samples)


def observed(h, pad=0):
    need(type(pad) is int and 0 <= pad <= 2)
    host = h[6:12]
    guest = h[12:18]
    for v in host, guest:
        need(len(v) == 6 and all(b > a for a,b in zip(v,v[1:])))
    widths = [b-a for a,b in zip(host[::2],host[1::2])]
    need(max(widths) < 100_000_000)
    lower = 0
    upper = 100_000_000_000
    for i, j in [(0,2), (0,4), (2,4)]:
        lower = max(lower, Fraction((guest[j]-guest[i+1]-2*pad)*h[5], host[j+1]-host[i]))
        upper = min(upper, Fraction((guest[j+1]-guest[i]+2*pad)*h[5], host[j]-host[i+1]))
    need(0 < lower <= upper)
    begin = max(host[i]-guest[i+1]-pad for i in (0,2,4))
    end = min(host[i+1]-guest[i]+pad for i in (0,2,4))
    return lower, upper, max(0,begin-end)


def audit(h, rows):
    duration, prior, ticks, lo, hi, selected = h[:6]
    samples, wraps = unwrap(prior, rows)
    a, b, _, _ = bounds(samples, True)
    need(samples[-1][2] == ticks and (floor(a), ceil(b)) == (lo, hi))
    need(selected == (lo+hi)//2 and (hi-lo)*2_000_000 <= lo)
    need(199*prior <= 200*lo <= 200*hi <= 201*prior)
    c, d, left, right = bounds(samples)
    need(a <= c < d <= b)
    lower, upper, excluded = observed(h)
    return (duration, ticks, floor(c)+1, ceil(d)-1, floor(lower),
            ceil(upper), excluded, wraps, *left, *right)


# The normalized down-counter starts at 0. The first decrement wraps.
EXPECTED = [[300,9774667,4491529254,4491529460,4491526051,4491533840,0,150,22,227,3,228],[600,9774724,4491526854,4491527215,4491525235,4491533649,0,150,84,187,81,256],[1800,9774655,4491531177,4491531386,4491532123,4491533103,334484,150,45,199,27,218]]


class PhaseTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.data = Path(__file__).with_name("pit_relative.tsv").read_bytes()
        need(sha256(cls.data).hexdigest() == PIN)
        cls.runs = cases(cls.data)
        cls.details = []

    @classmethod
    def tearDownClass(cls):
        # Merged stdout/stderr must keep each verbose unittest record intact.
        for line in cls.details:
            print(line, flush=True)

    def test_all_pairs(self):
        for (h, rows), expected in zip(self.runs, EXPECTED):
            actual = audit(h, rows)
            self.assertEqual(list(actual), expected)
            self.details.append("PIT_CASE " + " ".join(map(str, actual)))

    def test_origin_is_irrelevant_to_elapsed_counts(self):
        for h, rows in self.runs:
            base, wraps = unwrap(h[1], rows)
            self.assertEqual(wraps, (h[2]+65535)//65536)
            seen = set()
            for start in range(0,65535,255):
                shifted = [(i,a,b,(d+start)%65536) for i,a,b,d in rows]
                result, transitions = unwrap(h[1], shifted)
                self.assertEqual(result, base)
                self.assertEqual(transitions, (h[2]+65535-start)//65536)
                seen.add(transitions)
            self.assertEqual(seen, {149,150})

    def test_independent_phase_construction(self):
        for h, rows in self.runs:
            s, _ = unwrap(h[1], rows)
            lo, hi, _, _ = bounds(s)
            for f in (lo, hi, floor(lo), ceil(hi)):
                self.assertFalse(feasible(s, f))
            for f in ((lo+hi)/2, h[5], floor(lo)+1, ceil(hi)-1):
                self.assertTrue(feasible(s, f))
            # Prove integer range independently of the extreme pair indexes.
            actual = [k for k in range(h[3]-1,h[4]+2) if feasible(s, k)]
            self.assertEqual(actual, list(range(floor(lo)+1,ceil(hi))))

    def test_disjoint_after_rounding(self):
        for h, rows in self.runs:
            l, u, r = observed(h, 2)
            if h[0] == 1800:
                self.assertGreater(l-h[4], 688)
                self.assertGreaterEqual(r, 334480)
                self.assertGreater(l, h[5])
            else:
                self.assertLessEqual(l,h[5])
                self.assertGreaterEqual(u,h[5])
                self.assertEqual(r, 0)
        self.details.append("PIT_LIMIT phase_ns=334484 padded_ns=334480 denied=1 regrade=0")

    def test_sign_of_frequency_error(self):
        # An overestimated CPU frequency makes the programmed period LONGER.
        assumed = PIT
        proposed = Fraction(3579545, 3)
        self.assertLess(1000*proposed/assumed, 1000)
        self.assertGreater(observed(self.runs[-1][0])[0], self.runs[-1][0][5])

    def test_one_revolution_is_not_invisible(self):
        for h, rows in self.runs:
            for index in (1, 16, 128, 256):
                extra = ceil(Fraction(65536*h[1], PIT))
                changed = [(i, a+extra, b+extra, d) if i >= index else (i,a,b,d)
                           for i,a,b,d in rows]
                with self.assertRaises(ValueError):
                    unwrap(h[1], changed)
                with self.assertRaises(ValueError):
                    audit(h[:2]+(h[2]+65536,)+h[3:], rows)

    def test_shared_phase_infeasible(self):
        # Pairwise widths alone hide this inconsistent intermediate jump.
        s = [(1,2,0),(1001,1002,1000),(2001,2002,2008)]
        self.assertFalse(feasible(s,PIT))
        with self.assertRaises(ValueError):
            bounds(s)

    def test_corruptions(self):
        n = 0
        for h, rows in self.runs:
            for i in range(len(rows)):
                idx,x,y,c = rows[i]
                for bad in ((idx+1,x,y,c),(idx,x,y,65536),(idx,y,x,c)):
                    with self.assertRaises(ValueError):
                        unwrap(h[1],rows[:i]+[bad]+rows[i+1:])
                    n += 1
            with self.assertRaises(ValueError):
                unwrap(h[1],rows[1:])
            with self.assertRaises(ValueError):
                audit(h[:5]+(h[5]+1,)+h[6:],rows)
            with self.assertRaises(ValueError):
                observed(h[:8]+(h[7],)+h[9:])
        self.assertEqual(n,2313)
        self.details.append("PIT_REFUSE ordinal_count_latch=2313 skipped=3 changed=3 host=3 wraps=24")

    def test_data_contract(self):
        for b in (self.data[:-1],self.data+b"\n",self.data.replace(b"300\t",b"0300\t",1),
                  self.data.replace(b"300\t",b"299\t",1),self.data[1:],b"1\n"*32001):
            with self.assertRaises(ValueError):
                cases(b)

    def test_strict_edge(self):
        # Endpoint equality never licenses a phase. Half-open upper bounds matter.
        s = [(1,2,0),(5,6,2)]
        self.assertFalse(feasible(s,PIT))
        self.assertTrue(feasible(s,PIT+1))
        self.assertFalse(feasible(s,5*PIT))
        self.assertTrue(feasible(s,5*PIT-1))


if __name__ == "__main__":
    unittest.main(verbosity=2)
