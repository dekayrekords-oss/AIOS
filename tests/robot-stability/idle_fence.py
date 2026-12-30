"""Isolated coordination proof. Never creates, signals, or stops a worker.

Only cooperating writers can use a common admission transaction. A board,
editor or wake path outside this fence disqualifies the protocol. A claimed
simulated transition remains outstanding across restart until an authoritative
matching outcome arrives. The claim is inert data and has no effect adapter.
"""
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, replace
from itertools import permutations
from pathlib import Path
import sqlite3
import tempfile
from threading import Barrier
import unittest

QUIET = 60_000
FRESH = 250


def number(x):
    return type(x) is int and 0 < x < 2**63


@dataclass(frozen=True, slots=True)
class Key:
    space: int
    worker: int
    launch: int

    def pair(self):
        return (self.space, self.worker)

    def valid(self):
        return all(number(x) for x in (*self.pair(), self.launch))


@dataclass(frozen=True, slots=True)
class Envelope:
    key: Key
    assignment: int
    revision: int
    dispatch: int

    def valid(self):
        return (type(self.key) is Key and self.key.valid() and
                all(number(x) for x in (self.assignment, self.revision, self.dispatch)))


@dataclass(frozen=True, slots=True)
class Stamp:
    key: Key
    serial: int
    phase: str


# The input writer must atomically revoke the reservation on any change.
# No missing or ambiguous authority is treated as an all-clear.
GATES = ("shared_ingress", "clock_known", "exact_terminal", "screen_known",
         "board_known", "no_hold", "no_draft", "no_active", "worker_idle")


@dataclass(frozen=True, slots=True)
class Sample:
    stamp: Stamp
    epoch: int
    now: int
    gates: tuple

    def ready(self):
        return (type(self.stamp) is Stamp and type(self.stamp.key) is Key and
                self.stamp.key.valid() and number(self.stamp.serial) and
                number(self.epoch) and number(self.now) and
                type(self.gates) is tuple and len(self.gates) == len(GATES)
                and all(x is True for x in self.gates))


SCHEMA = """
CREATE TABLE IF NOT EXISTS units (
    space INTEGER, worker INTEGER, launch INTEGER, serial INTEGER, phase TEXT,
    epoch INTEGER, touched INTEGER, last INTEGER, demand INTEGER, effect INTEGER,
    PRIMARY KEY(space,worker)
);
CREATE TABLE IF NOT EXISTS requests (
    space INTEGER, worker INTEGER, launch INTEGER, task INTEGER, rev INTEGER,
    dispatch INTEGER, stage TEXT,
    PRIMARY KEY(space,dispatch), UNIQUE(space,task,rev)
);
CREATE TABLE IF NOT EXISTS effects (
    space INTEGER, worker INTEGER, launch INTEGER, serial INTEGER, phase TEXT, outcome TEXT,
    PRIMARY KEY(space,worker,serial)
);
"""


class Ledger:
    """One connection per caller to one private test ledger.

    The only work-consuming transition is receive, and it requires the exact
    envelope and launch. Starting another generation never moves a request.
    """
    def __init__(self, file, *, participating=False):
        self.db = sqlite3.connect(file, timeout=8, isolation_level=None)
        self.db.row_factory = sqlite3.Row
        self.db.executescript(SCHEMA)
        self.enabled = participating is True

    def _one(self, statement, params):
        return self.db.execute(statement, params).fetchone()

    def _commit(self, op, fault=None):
        with self.db:
            self.db.execute("BEGIN IMMEDIATE")
            result = op()
            if fault is not None:
                fault()
            return result

    def create(self, key, epoch, tick):
        if type(key) is not Key or not key.valid() or not number(epoch) or not number(tick):
            return False
        return self._commit(lambda: self.db.execute(
            "INSERT OR IGNORE INTO units VALUES(?,?,?,1,'awake',?,?,?,0,0)",
            (*key.pair(), key.launch, epoch, tick, tick)).rowcount == 1)

    def row(self, key):
        if type(key) is not Key or not key.valid():
            return None
        return self._one("SELECT * FROM units WHERE space=? AND worker=? AND launch=?",
                         (*key.pair(), key.launch))

    def read(self, key):
        row = self.row(key)
        return Stamp(key, row["serial"], row["phase"]) if row else None

    def _change(self, row, **changes):
        new = {**dict(row), **changes, "serial":row["serial"]+1}
        used = self.db.execute("""
            UPDATE units SET launch=:launch,serial=:serial,phase=:phase,epoch=:epoch,
                             touched=:touched,last=:last,demand=:demand,effect=:effect
            WHERE space=:space AND worker=:worker AND serial=:serial-1""", new)
        if used.rowcount != 1:
            raise RuntimeError("inconsistent ledger")
        return Stamp(Key(new["space"], new["worker"], new["launch"]), new["serial"], new["phase"])

    def _pending(self, key):
        return bool(self._one("SELECT 1 FROM requests WHERE space=? AND worker=? "
                              "AND stage IN ('queued','received')", key.pair()))

    def ticket(self, env):
        if type(env) is not Envelope or not env.valid():
            return None
        return self._one("SELECT stage FROM requests WHERE space=? AND worker=? AND launch=? "
                         "AND task=? AND rev=? AND dispatch=?",
                         (*env.key.pair(), env.key.launch, env.assignment, env.revision, env.dispatch))

    def submit(self, env, fault=None):
        if type(env) is not Envelope or not env.valid():
            return "invalid"

        def apply():
            key = env.key
            if self.ticket(env):
                return "duplicate"
            unit = self.row(key)
            if not unit or self._one("SELECT 1 FROM requests WHERE space=? AND dispatch=?",
                                      (key.space, env.dispatch)):
                return "stale"
            prev = self._one("SELECT * FROM requests WHERE space=? AND task=? ORDER BY rev DESC LIMIT 1",
                             (key.space, env.assignment))
            if prev:
                if (prev["rev"] >= env.revision or prev["worker"] != key.worker or
                        prev["stage"] != "queued" or prev["launch"] >= key.launch):
                    return "stale"
                # Only a new explicit revision for the confirmed newer launch
                # can replace a stranded envelope. Preserve the previous one.
                self.db.execute("UPDATE requests SET stage='replaced' WHERE space=? AND dispatch=?",
                                (key.space, prev["dispatch"]))
            self.db.execute("INSERT INTO requests VALUES(?,?,?,?,?,?,'queued')",
                            (*key.pair(), key.launch, env.assignment, env.revision, env.dispatch))
            phase = unit["phase"]
            self._change(unit, phase="awake" if phase == "reserved" else phase)
            return "queued"
        return self._commit(apply, fault)

    def receive(self, env):
        if type(env) is not Envelope or not env.valid():
            return False

        def apply():
            unit, work = self.row(env.key), self.ticket(env)
            if not unit or unit["phase"] != "awake" or not work or work["stage"] != "queued":
                return False
            self.db.execute("UPDATE requests SET stage='received' WHERE space=? AND dispatch=?",
                            (env.key.space, env.dispatch))
            self._change(unit)
            return True
        return self._commit(apply)

    def touch(self, key, epoch, tick, *, wake=False):
        def apply():
            unit = self.row(key)
            if not unit:
                return False
            if (not number(epoch) or not number(tick) or type(wake) is not bool or
                    epoch != unit["epoch"] or tick < unit["last"]):
                # A trusted ingress losing its clock freezes effect admission.
                self._change(unit, epoch=0)
                return False
            phase = unit["phase"]
            self._change(unit, phase="awake" if phase == "reserved" else phase,
                         touched=tick, last=tick, demand=int(unit["demand"] or
                         (wake and phase in ("draining", "asleep"))))
            return True
        return self._commit(apply)

    def idle(self, observed, now, fault=None):
        if not self.enabled or type(observed) is not Sample or not observed.ready() or not number(now):
            return None

        def apply():
            s = observed.stamp
            a = self.row(s.key)
            if (not a or observed.epoch != a["epoch"] or s.phase not in ("awake","reserved")
                    or self.read(s.key) != s or observed.now < a["last"] or
                    not 0 <= now-observed.now <= FRESH or now-a["touched"] < QUIET
                    or self._pending(s.key) or a["demand"]):
                return None
            if s.phase == "awake":
                return self._change(a, phase="reserved", last=now)
            return self._emit(a, "draining", now)
        return self._commit(apply, fault)

    def _emit(self, a, phase, tick):
        token = self._change(a, phase=phase, effect=a["serial"]+1, last=tick)
        self.db.execute("INSERT INTO effects VALUES(?,?,?,?,?,'open')",
                        (*token.key.pair(), token.key.launch, token.serial, token.phase))
        return token

    def start(self, observed, now):
        if not self.enabled or type(observed) is not Sample or not observed.ready() or not number(now):
            return None

        def apply():
            s = observed.stamp
            a = self.row(s.key)
            if (not a or s.phase != "asleep" or self.read(s.key) != s or not number(s.key.launch+1) or
                    a["epoch"] != observed.epoch or observed.now < a["last"] or
                    not 0 <= now-observed.now <= FRESH or
                    not (a["demand"] or self._pending(s.key))):
                return None
            return self._emit(a, "starting", now)
        return self._commit(apply)

    def outcome(self, token, disposition, now, fault=None):
        if (not self.enabled or type(token) is not Stamp or type(token.key) is not Key or
                not token.key.valid() or not number(token.serial) or not number(now) or
                type(disposition) is not str or type(token.phase) is not str or
                (token.phase, disposition) not in (("draining","stopped"),("draining","still-awake"),
                                                    ("starting","started"),("starting","still-asleep"))):
            return False

        def apply():
            k = token.key
            a = self.row(k)
            if (not a or token.phase != a["phase"] or token.serial != a["effect"] or now < a["last"]):
                return False
            used = self.db.execute("UPDATE effects SET outcome=? WHERE space=? AND worker=? AND launch=? "
                                   "AND serial=? AND phase=? AND outcome='open'",
                                   (disposition,*k.pair(),k.launch,token.serial,token.phase))
            if used.rowcount != 1:
                raise RuntimeError("missing effect")
            awake = disposition in ("still-awake","started")
            self._change(a, launch=k.launch+int(disposition=="started"), last=now, touched=now,
                         phase="awake" if awake else "asleep", effect=0, demand=0 if awake else a["demand"])
            return True
        return self._commit(apply, fault)


OK = (True,) * len(GATES)
OLD = Key(1, 4, 10)


def sample(log, key=OLD, tick=61_000):
    return Sample(log.read(key), 5, tick, OK)


def envelope(key=OLD, task=12):
    return Envelope(key, task, 1, task+400)


class Interleavings(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.file = Path(self.tmp.name) / "offline.db"
        self.a, self.b = self.connect(), self.connect()
        self.assertTrue(self.a.create(OLD, 5, 1000))

    def connect(self, enabled=True):
        x = Ledger(self.file, participating=enabled)
        self.addCleanup(x.db.close)
        return x

    def reserve(self, key=OLD):
        x = self.a.idle(sample(self.a, key), 61_000)
        self.assertIsNotNone(x)
        self.assertEqual(x.phase, "reserved")
        return sample(self.b, key)

    def claim(self, key=OLD):
        token = self.a.idle(self.reserve(key), 61_000)
        self.assertIsNotNone(token)
        self.assertEqual(token.phase, "draining")
        return token

    def effects(self):
        return self.b.db.execute("SELECT count(*) FROM effects").fetchone()[0]

    def test_last_check_gap_and_original_failure_detector(self):
        old_read = not self.a._pending(OLD)
        stale = self.reserve()
        self.assertEqual(self.b.submit(envelope()), "queued")
        # The uncoordinated implementation acts on its old board snapshot.
        unsafe = int(old_read and self.a._pending(OLD))
        self.assertEqual(unsafe, 1)
        self.assertIsNone(self.a.idle(stale, 61_000))
        self.assertEqual(self.effects(), 0)
        self.assertTrue(self.b.receive(envelope()))
        self.assertFalse(self.a.receive(envelope()))
        self.assertIsNone(self.a.idle(sample(self.b), 61_000))
        print("LAST_READ old_would_stop=1 admitted_stops=0 exact_receipt=1")

    def test_every_order_of_claim_submit_and_wake(self):
        wins = 0
        for i, order in enumerate(permutations("CSW")):
            k = replace(OLD, space=40+i)
            self.assertTrue(self.b.create(k, 5, 1000))
            spec = self.reserve(k)
            work = envelope(k)
            for op in order:
                if op == "C":
                    grant = self.a.idle(spec, 61_000)
                if op == "W":
                    self.assertTrue(self.b.touch(k, 5, 61_000, wake=True))
                if op == "S":
                    self.assertEqual(self.b.submit(work), "queued")
            self.assertEqual(grant is not None, order[0] == "C")
            if grant:
                wins += 1
                self.assertFalse(self.b.receive(work))
                self.assertEqual(self.b.ticket(work)["stage"], "queued")
                self.assertTrue(self.b.outcome(grant, "still-awake", 61_001))
            self.assertTrue(self.a.receive(work))
            self.assertFalse(self.b.receive(work))
            self.assertIsNone(self.a.idle(spec, 61_001))
        self.assertEqual(wins, 2)
        self.assertEqual(self.effects(), wins)
        print("ORDER permutations=6 claim_first=2 stale_claims=4 duplicate_receipts=0")

    def test_concurrent_separate_connections(self):
        # Independent transactions contend on the same file. The deterministic
        # cases above require both possible orderings even on a slow machine.
        def race(op, step, item, gate):
            y = Ledger(self.file, participating=True)
            try:
                gate.wait(timeout=10)
                if op == "stop":
                    return y.idle(step, 61_000)
                return y.submit(item)
            finally:
                y.db.close()

        count = 0
        with ThreadPoolExecutor(max_workers=2) as pool:
            for i in range(32):
                k = replace(OLD, space=100+i)
                self.assertTrue(self.a.create(k, 5, 1000))
                step, item = self.reserve(k), envelope(k)
                gate = Barrier(2)
                first = pool.submit(race, "stop", step, item, gate)
                second = pool.submit(race, "offer", step, item, gate)
                token = first.result(timeout=20)
                self.assertEqual(second.result(timeout=20), "queued")
                self.assertEqual(self.b.ticket(item)["stage"], "queued")
                self.assertEqual(self.a.receive(item), token is None)
                if token:
                    count += 1
                    self.assertEqual(self.a.read(k).phase, "draining")
                    self.assertTrue(self.a.outcome(token, "still-awake", 61_001))
                    self.assertTrue(self.b.receive(item))
                self.assertFalse(self.b.receive(item))
                self.assertIsNone(self.a.idle(step, 61_002))
        self.assertEqual(self.effects(), count)
        print("CONTEND pairs=32 claim_first=%d assignment_first=%d unsafe=0" % (count,32-count))

    def test_restart_after_claim_and_explicit_new_revision(self):
        claimed = self.claim()
        self.assertEqual(self.b.submit(envelope()), "queued")
        other = self.connect()
        self.assertIsNone(other.idle(sample(other), 61_000))
        self.assertIsNone(other.start(sample(other), 61_000))
        self.assertFalse(other.outcome(claimed, "unknown", 61_010))
        self.assertFalse(other.receive(envelope()))
        self.assertEqual(self.effects(), 1)
        self.assertTrue(other.outcome(claimed, "stopped", 61_010))
        self.assertFalse(self.a.outcome(claimed, "stopped", 61_011))
        self.assertFalse(other.receive(envelope()))
        snap = sample(other, tick=61_010)
        launch = self.a.start(snap, 61_011)
        self.assertIsNotNone(launch)
        self.assertIsNone(other.start(snap, 61_011))
        self.assertFalse(other.outcome(claimed,"still-awake",61_012))
        self.assertTrue(self.b.outcome(launch, "started", 61_012))
        self.assertFalse(self.a.outcome(launch, "started", 61_012))
        new = replace(OLD, launch=OLD.launch+1)
        self.assertIsNone(other.read(OLD))
        self.assertEqual(other.read(new).phase, "awake")
        self.assertFalse(other.receive(envelope()))
        self.assertEqual(other.submit(envelope()), "duplicate")
        self.assertEqual(other.submit(envelope(new)), "stale")
        replacement = replace(envelope(new), revision=2, dispatch=600)
        self.assertEqual(self.b.submit(replacement), "queued")
        self.assertTrue(other.receive(replacement))
        self.assertEqual(other.ticket(envelope())["stage"], "replaced")
        self.assertFalse(self.b.receive(envelope()))
        self.assertEqual(self.effects(), 2)
        print("RESTART stops=1 starts=1 auto_deliveries=0 explicit_revisions=1")

    def test_touch_and_authority(self):
        held = self.reserve()
        d = self.connect(False)
        self.assertIsNone(d.idle(held, 61_000))
        self.assertTrue(self.b.touch(OLD, 5, 61_001))
        self.assertIsNone(self.a.idle(held, 61_001))
        self.assertIsNone(self.a.idle(sample(self.a, tick=121_000), 121_000))
        next_attempt = sample(self.a, tick=121_001)
        self.assertIsNotNone(self.a.idle(next_attempt, 121_001))
        now_ready = sample(self.a,tick=121_002)
        self.assertFalse(self.b.touch(OLD, 5, 121_000))
        self.assertIsNone(self.a.idle(now_ready, 121_002))
        self.assertIsNone(self.a.idle(sample(self.a,tick=181_001), 181_001))
        self.assertEqual(self.effects(), 0)

    def test_every_veto_at_both_boundaries(self):
        n = 0
        for where in ("reserve","claim","start"):
            if where == "claim":
                self.reserve()
            if where == "start":
                grant = self.a.idle(sample(self.a), 61_000)
                self.assertTrue(self.b.touch(OLD, 5, 61_000, wake=True))
                self.assertTrue(self.b.outcome(grant, "stopped", 61_000))
            valid = sample(self.a)
            operation = self.b.start if where == "start" else self.b.idle
            for i in range(len(GATES)):
                for value in (False, None, 1):
                    gates = OK[:i]+(value,)+OK[i+1:]
                    self.assertIsNone(operation(replace(valid,gates=gates), 61_000))
                    n += 1
            for broken in [replace(valid,epoch=6),replace(valid,gates=OK[:-1]),
                           replace(valid,now=61_001),replace(valid,gates=OK+(True,))]:
                self.assertIsNone(operation(broken, 61_000))
            self.assertIsNone(operation(valid, 61_251))
            self.assertEqual(sample(self.a), valid)
        self.assertEqual(n, 81)
        self.assertEqual(self.effects(), 1)
        print("VETO gates=9 boundaries=3 checks=81 invalid_time_or_shape=15")

    def test_crash_rollback_covers_each_shared_write(self):
        class Interruption(Exception):
            pass

        def fault():
            raise Interruption()

        reserved = self.reserve()
        with self.assertRaises(Interruption):
            self.b.submit(envelope(),fault)
        self.assertIsNone(self.a.ticket(envelope()))
        self.assertEqual(sample(self.a), reserved)
        with self.assertRaises(Interruption):
            self.a.idle(reserved, 61_000, fault)
        self.assertEqual(sample(self.b), reserved)
        self.assertEqual(self.effects(), 0)
        claim = self.a.idle(reserved, 61_000)
        self.assertEqual(self.b.submit(envelope()), "queued")
        with self.assertRaises(Interruption):
            self.b.outcome(claim,"stopped",61_001,fault)
        self.assertEqual(self.effects(), 1)
        self.assertFalse(self.b.receive(envelope()))
        self.assertEqual(self.connect().read(OLD).phase,"draining")
        self.assertTrue(self.a.outcome(claim,"still-awake",61_003))
        self.assertTrue(self.b.receive(envelope()))

    def test_effect_aba_and_context_separation(self):
        stale = self.claim()
        self.assertTrue(self.a.outcome(stale,"still-awake",61_001))
        self.assertIsNotNone(self.b.idle(sample(self.b,tick=121_001),121_001))
        live = self.b.idle(sample(self.b,tick=121_001),121_001)
        self.assertNotEqual(live.serial, stale.serial)
        self.assertFalse(self.b.outcome(stale,"stopped",121_002))
        for change in (dict(space=2),dict(worker=5),dict(launch=11),dict(space=True)):
            bad = replace(live,key=replace(OLD,**change))
            self.assertFalse(self.a.outcome(bad,"stopped",121_002))
        self.assertFalse(self.b.outcome(replace(live,phase="starting"),"started",121_002))
        self.assertFalse(self.a.outcome(live,"stopped",121_000))
        self.assertTrue(self.a.outcome(live,"stopped",121_002))
        self.assertIsNone(self.a.start(sample(self.a,tick=121_002),121_002))

    def test_two_wakes_coalesce_and_interrupted_start_needs_receipt(self):
        stop = self.claim()
        self.assertTrue(self.b.outcome(stop,"stopped",61_001))
        self.assertTrue(self.b.touch(OLD, 5, 61_002,wake=True))
        before = sample(self.b,tick=61_003)
        self.assertTrue(self.a.touch(OLD, 5, 61_003,wake=True))
        self.assertIsNone(self.b.start(before,61_003))
        start = self.a.start(sample(self.a,tick=61_003),61_003)
        self.assertIsNotNone(start)
        self.assertTrue(self.b.touch(OLD, 5, 61_004,wake=True))
        other = self.connect()
        self.assertEqual(self.effects(), 2)
        self.assertFalse(other.outcome(start,"timeout",61_005))
        self.assertIsNone(other.start(sample(other,tick=61_005),61_005))
        self.assertTrue(other.outcome(start,"still-asleep",61_006))
        again = other.start(sample(other,tick=61_006),61_006)
        self.assertIsNotNone(again)
        self.assertFalse(other.outcome(start,"started",61_007))
        self.assertTrue(other.outcome(again,"started",61_007))
        self.assertEqual(self.effects(), 3)

    def test_foreign_identity_and_duplicate_dispatch(self):
        claim = self.claim()
        other = replace(OLD,worker=21)
        self.assertTrue(self.b.create(other,5,1000))
        env = envelope()
        self.assertEqual(self.a.submit(env),"queued")
        self.assertEqual(self.b.submit(replace(env,key=other)), "stale")
        self.assertEqual(self.b.submit(replace(env,key=other,dispatch=600,revision=2)),"stale")
        self.assertEqual(self.b.submit(replace(env,dispatch=True)), "invalid")
        self.assertEqual(self.a.submit(replace(env,assignment=-1)), "invalid")
        self.assertFalse(self.a.receive(replace(env,key=other)))
        self.assertTrue(self.b.outcome(claim,"still-awake",61_004))
        self.assertTrue(self.b.receive(env))
        self.assertEqual(self.a.submit(env),"duplicate")
        self.assertEqual(self.b.submit(replace(env,dispatch=800,revision=2)), "stale")
        self.assertFalse(self.a.create(OLD,5,69))
        self.assertEqual(self.b.ticket(env)["stage"],"received")


if __name__ == "__main__":
    unittest.main(verbosity=2)
