"""Host-only diagnostic for paired monotonic-clock observations of a 1 kHz guest.

Each event is recorded before and after a guest marker and bracketed by the
last host observation before the byte and the first one containing the byte.
A fixed offset cancels. Constant relative rate is a separate assumption.
Only independent trace acquisition can establish coverage and provenance.
This module cannot promote a run or change the scheduler's scoring rules.
"""

from dataclasses import dataclass
from fractions import Fraction
from itertools import combinations
import unittest


@dataclass(frozen=True)
class Envelope:
    samples: tuple
    minimum_hz: Fraction
    maximum_hz: Fraction
    offset_lower_ns: int
    offset_upper_ns: int
    pairs: int

    @property
    def excluded_ns(self):
        return max(0, self.offset_lower_ns - self.offset_upper_ns)

    @property
    def diagnosis(self):
        if self.minimum_hz > self.maximum_hz:
            return "variable-rate-or-inconsistent"
        if self.excluded_ns:
            return "nominal-excluded"
        return "nominal-compatible"

    def residual_at(self, observations, selected_hz, proposed_hz):
        """Counterfactual common-offset gap after scaling the original stamps."""
        if any(type(f) is not int or not 0 < f < 2**63
               for f in (selected_hz, proposed_hz)):
            raise ValueError("frequency")
        if type(observations) is not tuple or observations != self.samples or analyze(observations, len(self.samples)) != self:
            raise ValueError("different envelope")
        scale = Fraction(selected_hz, proposed_hz)
        lower = max(x - b * scale for _, a, b, x, y in observations)
        upper = min(y - a * scale for _, a, b, x, y in observations)
        return max(Fraction(0), lower - upper)


def analyze(observations, expected):
    """Require an independently declared contiguous schedule of marker IDs.

    Records are (ordinal, guest_lo, guest_hi, host_lo, host_hi), in ns.
    Host and guest origins may differ. Each clock is strictly ordered
    between observations. The count limit bounds the pairwise analysis.
    """
    if type(expected) is not int or not 3 <= expected <= 128:
        raise ValueError("schedule")
    if type(observations) is not tuple or len(observations) != expected:
        raise ValueError("coverage")
    for i, row in enumerate(observations):
        if type(row) is not tuple or len(row) != 5:
            raise ValueError("record")
        if any(type(v) is not int or not -(2**63) <= v < 2**63 for v in row):
            raise ValueError("integer domain")
        idx, a, b, x, y = row
        if idx != i or b < a or y < x:
            raise ValueError("marker or bracket")
        if i and (a <= observations[i-1][2] or x <= observations[i-1][4]):
            raise ValueError("missing strict order")

    # For g = r*h + c, each pair constrains the same r. Intersect ALL
    # pairs, not just adjacent spans or the first and last marker.
    low, high, count = Fraction(0), None, 0
    for (_, a, b, x, y), (_, c, d, z, w) in combinations(observations, 2):
        low = max(low, Fraction(1000 * (c - b), w - x))
        ceiling = Fraction(1000 * (d - a), z - y)
        high = ceiling if high is None else min(high, ceiling)
        count += 1
    return Envelope(observations, low, high,
                    max(x - b for _, a, b, x, y in observations),
                    min(y - a for _, a, b, x, y in observations), count)


# Independent zero points removed. These three intervals are an observed
# counterexample. They are neither the guest control records nor a replay.
DENSE = (
    (0, 0, 45987, 0, 165672),
    (1, 3986577985, 3986604876, 3986379357, 3986608017),
    (2, 1800048197547, 1800048246269, 1800047551205, 1800047817076),
)


def exact(*times):
    return tuple((i, a, a, b, b) for i, (a, b) in enumerate(times))


class ClockTests(unittest.TestCase):
    def test_observed_counterexample(self):
        r = analyze(DENSE, 3)
        self.assertEqual((r.pairs, r.excluded_ns, r.diagnosis), (3, 334484, "nominal-excluded"))
        self.assertGreater(r.minimum_hz, Fraction("1000.000185"))
        self.assertLess(r.maximum_hz, Fraction("1000.000404"))
        self.assertLess(r.minimum_hz, r.maximum_hz)
        self.assertEqual(r.minimum_hz, Fraction(1000 * (1800048197547 - 45987),
                                                1800047817076 - 0))

    def test_calibration_sweep(self):
        r = analyze(DENSE, 3)
        selected = 4491531289
        for f, gap in [(4491531144, Fraction(73473011881079, 187147131)),
                       (selected, Fraction(334484)),
                       (4491531434, Fraction(620669209096928, 2245765717))]:
            self.assertEqual(r.residual_at(DENSE, selected, f), gap)
        self.assertGreater(r.minimum_hz * selected, 1000 * 4491531434)

    def test_sparse_can_conceal_drift(self):
        wide = tuple((i, a, b, x - 500000, y + 500000) for i, a, b, x, y in DENSE)
        s = analyze(wide, 3)
        self.assertEqual(s.diagnosis, "nominal-compatible")
        self.assertLessEqual(s.minimum_hz, 1000)
        self.assertGreaterEqual(s.maximum_hz, 1000)
        self.assertEqual(analyze(DENSE, 3).diagnosis, "nominal-excluded")

    def test_shifted_origins(self):
        shifted = tuple((i, a - 10**12, b - 10**12, x + 772, y + 772)
                        for i, a, b, x, y in DENSE)
        s, d = analyze(shifted, 3), analyze(DENSE, 3)
        self.assertEqual((s.minimum_hz, s.maximum_hz, s.excluded_ns),
                         (d.minimum_hz, d.maximum_hz, d.excluded_ns))
        self.assertEqual(s.offset_upper_ns - d.offset_upper_ns, 10**12 + 772)

    def test_interior_excursion_with_perfect_endpoints(self):
        r = analyze(exact((0, 0), (10**9, 10**9 + 1), (2*10**9, 2*10**9)), 3)
        self.assertEqual(r.excluded_ns, 1)
        self.assertEqual(r.diagnosis, "variable-rate-or-inconsistent")

    def test_exact_contact(self):
        r = analyze(((0, 0, 0, 0, 5), (1, 100, 100, 104, 108),
                     (2, 200, 200, 205, 208)), 3)
        self.assertEqual(r.offset_lower_ns, r.offset_upper_ns)
        self.assertEqual(r.diagnosis, "nominal-compatible")
        self.assertEqual(r.maximum_hz, 1000)

    def test_nonadjacent_constraint(self):
        # Each adjacent pair admits a common offset. The outer pair does not.
        r = analyze(((0, 0, 0, 0, 2), (1, 100, 100, 102, 104),
                     (2, 200, 200, 204, 206)), 3)
        self.assertEqual((r.diagnosis, r.excluded_ns), ("nominal-excluded", 2))
        self.assertLess(r.maximum_hz, 1000)

    def test_large_distinct_integers(self):
        start = 2**62
        r = analyze(exact(*[(start+i, -start+i) for i in range(128)]), 128)
        self.assertEqual((r.minimum_hz, r.maximum_hz, r.pairs), (1000, 1000, 8128))

    def test_declared_coverage(self):
        for n in (0, 2, 4, 129, True, 3.0):
            self.assertRaises(ValueError, analyze, DENSE, n)
        points = exact(*[(i*100, i*100) for i in range(9)])
        for i in range(9):
            shortened = points[:i]+points[i+1:]
            self.assertRaises(ValueError, analyze, shortened, 9)
            if i < 8:
                self.assertRaises(ValueError, analyze, shortened, 8)

    def test_ids_and_integer_types(self):
        self.assertRaises(ValueError, analyze, list(DENSE), 3)
        for idx in range(5):
            for v in (False, 0.0, "0", None, 2**63, -(2**63)-1):
                row = list(DENSE[1])
                row[idx] = v
                self.assertRaises(ValueError, analyze, (DENSE[0], tuple(row), DENSE[2]), 3)
        for row in ((), DENSE[0], DENSE[2], (1, 2, 3, 4, 5, 6), list(DENSE[1])):
            self.assertRaises(ValueError, analyze, (DENSE[0], row, DENSE[2]), 3)

    def test_invalid_boundaries(self):
        for row in ((1, 12, 11, 12, 12), (1, 9, 13, 10, 8), (1, 1, 12, 9, 12),
                    (1, 10, 15, 2, 12), (1, 10, 20, 10, 12), (1, 10, 11, 10, 20)):
            self.assertRaises(ValueError, analyze, ((0, 0, 1, 0, 2), row,
                                                     (2, 20, 21, 20, 21)), 3)

    def test_invalid_calibration(self):
        r = analyze(DENSE, 3)
        for f in (False, 0, 0.5, "1", -1, 2**63):
            self.assertRaises(ValueError, r.residual_at, DENSE, f, 1000)
            self.assertRaises(ValueError, r.residual_at, DENSE, 1000, f)
        self.assertRaises(ValueError, r.residual_at, exact((0, 0), (1, 1), (2, 2)), 1, 1)

    def test_independent_offset_oracle(self):
        # Exhaust all integer offsets in a small synthetic domain. Expected
        # compatibility does not use rate bounds or the interval formula.
        from itertools import product
        for widths in product(range(3), repeat=3):
            for shifts in product(range(-2, 3), repeat=3):
                points = tuple((i, i*10, i*10+1, i*10+s, i*10+s+w)
                               for i, (s, w) in enumerate(zip(shifts, widths)))
                offsets = [set(h-g for g in range(a, b+1) for h in range(x, y+1))
                           for _, a, b, x, y in points]
                common = bool(set.intersection(*offsets))
                r = analyze(points, 3)
                self.assertEqual(r.excluded_ns == 0, common)
                self.assertEqual(r.minimum_hz <= 1000 <= r.maximum_hz, common)
                self.assertEqual(r.diagnosis == "nominal-compatible", common)


if __name__ == "__main__":
    unittest.main(verbosity=2)
