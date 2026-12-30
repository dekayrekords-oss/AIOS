"""Offline revision projection. No agent, board, queue, or transport adapter.

A trusted local ingress must verify the writer, session, artifacts, review and
build receipts before calling offer. This model takes only fixed-schema facts.
Its source cursor counts durably admitted facts per producer, including stored
gaps. Its chain cursor counts contiguous projected facts per revision. They
commit in one transaction. All examples use synthetic identifiers.
"""
from dataclasses import asdict, dataclass, replace
from hashlib import sha256
from itertools import permutations
import json
from pathlib import Path
import sqlite3
import tempfile
import unittest

WRITERS = {
    "dispatch": 1, "hold": 1, "release": 1, "receipt": 2, "ack": 3,
    "work": 3, "checkpoint": 3, "wait": 3, "sleep": 4, "wake": 4,
    "deliver": 5, "review": 6, "pending": 7, "pass": 7, "fail": 7,
}
QUALITY = {"review", "pending", "pass", "fail"}
DIGEST = {"work", "checkpoint", "deliver"} | QUALITY
REF = {"wait", "sleep", "hold", "release"} | QUALITY


def ordinal(n):
    return type(n) is int and 0 < n < 2**63


@dataclass(frozen=True, slots=True)
class Fact:
    space: int
    task: int
    rev: int
    dispatch: int
    worker: int
    session: int
    seq: int
    sender: int
    eid: int
    parent_role: int
    parent: int
    kind: str
    epoch: int
    tick: int
    ref: int = 0
    artifact: str = ""

    def valid(self, origin):
        if type(self.kind) is not str or self.kind not in WRITERS:
            return False
        if not ordinal(origin) or WRITERS[self.kind] != origin or self.sender != origin:
            return False
        if not all(ordinal(x) for x in (*self.key(), self.dispatch, self.worker,
                self.session, self.seq, self.sender, self.eid, self.epoch, self.tick)):
            return False
        if not all(type(n) is int for n in (self.parent, self.parent_role, self.ref)):
            return False
        if self.kind == "dispatch":
            if self.seq != 1 or self.parent != 0 or self.parent_role != 0:
                return False
        elif self.seq <= 1 or not ordinal(self.parent) or self.parent_role not in WRITERS.values():
            return False
        if self.kind not in REF and self.ref != 0:
            return False
        if self.kind in REF and not ordinal(self.ref) and (self.kind != "sleep" or self.ref != 0):
            return False
        if type(self.artifact) is not str:
            return False
        if self.kind not in DIGEST:
            return self.artifact == ""
        return (len(self.artifact) == 64 and self.artifact != "0"*64 and
                all(c in "0123456789abcdef" for c in self.artifact))

    def key(self):
        return (self.space, self.task, self.rev)


def age(point, epoch, now):
    if point and point[0] == epoch and 0 < point[1] <= now:
        return now - point[1]
    return None


def apply(row, fact):
    """Mutate a speculative row. A rejected copy is never committed."""
    k, ref = fact.kind, fact.ref
    if (row["cursor"] + 1 != fact.seq or row["tip"] != [fact.parent_role, fact.parent] or
            row["binding"] != [fact.dispatch, fact.worker, fact.session]):
        return False
    stamp = [fact.epoch, fact.tick]
    if row["at"] and stamp < row["at"]:
        return False
    d = row["delivery"]
    if k == "dispatch" and not d:
        row.update(delivery="dispatched", queued=stamp)
    elif k == "hold" and not row["hold"] and ref > row["hold_floor"]:
        row.update(hold=ref, hold_floor=ref)
    elif k == "release" and row["hold"] == ref:
        row["hold"] = 0
    elif row["hold"] and k not in QUALITY:
        return False
    elif k == "receipt" and d == "dispatched":
        row.update(delivery="received")
    elif k == "ack" and d == "received" and row["activity"] != "asleep":
        row.update(delivery="acknowledged", ack=stamp)
    elif k == "sleep" and d != "delivered" and row["activity"] != "asleep":
        if ref != row["marker"]:
            return False
        row.update(activity="asleep", dependency=0)
    elif k == "wake" and row["activity"] == "asleep":
        row.update(activity="", dependency=0)
    elif k in QUALITY and d == "delivered" and row["artifact"] == fact.artifact:
        if k == "review" and ref > row["review"]:
            row["review"] = ref
        elif k == "pending" and not row["pending"] and ref > row["build"]:
            row["pending"] = ref
        elif k in ("pass", "fail") and ref == row["pending"]:
            row.update(pending=0, build=ref, result=k)
        else:
            return False
    elif d == "acknowledged" and row["activity"] != "asleep":
        if k in ("work", "checkpoint"):
            row.update(activity="active", marker=fact.eid, progress=stamp, dependency=0)
            if k == "checkpoint":
                row["checkpoint"] = stamp
        elif k == "wait":
            row.update(activity="waiting", dependency=ref)
        elif k == "deliver":
            row.update(delivery="delivered", artifact=fact.artifact, activity="",
                       dependency=0, progress=stamp)
        else:
            return False
    else:
        return False
    row.update(cursor=fact.seq, tip=[fact.sender, fact.eid], at=stamp)
    return True


def encode(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"))


def blank(f):
    return dict(binding=[f.dispatch, f.worker, f.session], cursor=0, tip=[0, 0],
                delivery="", activity="", hold=0, hold_floor=0, dependency=0,
                artifact="", review=0, pending=0, build=0, result="", marker=0,
                queued=None, ack=None, progress=None, checkpoint=None, at=None)


SCHEMA = """
CREATE TABLE IF NOT EXISTS revisions (
    space INTEGER, task INTEGER, rev INTEGER, dispatch INTEGER, session INTEGER,
    body TEXT NOT NULL, conflict INTEGER DEFAULT 0,
    PRIMARY KEY(space, task, rev), UNIQUE(space, dispatch), UNIQUE(space, task, session)
);
CREATE TABLE IF NOT EXISTS facts (
    space INTEGER, task INTEGER, rev INTEGER, seq INTEGER, sender INTEGER, eid INTEGER,
    parent_role INTEGER, parent INTEGER, kind TEXT, digest TEXT,
    body TEXT NOT NULL, waiting INTEGER DEFAULT 1,
    PRIMARY KEY(space, sender, eid), UNIQUE(space, task, rev, seq),
    UNIQUE(space, task, rev, parent_role, parent)
);
CREATE INDEX IF NOT EXISTS gaps ON facts(space, waiting, task, rev);
CREATE TABLE IF NOT EXISTS heads (
    space INTEGER, sender INTEGER, value INTEGER, PRIMARY KEY(space, sender)
);
"""


class Journal:
    """Caller-owned private SQLite database of synthetic records only."""

    def __init__(self, db):
        self.db = db
        self.db.executescript(SCHEMA)

    def one(self, sql, args):
        return self.db.execute(sql, args).fetchone()

    def offer(self, f, origin, before_commit=None):
        if type(f) is not Fact or not f.valid(origin):
            return "invalid"
        with self.db:
            self.db.execute("BEGIN IMMEDIATE")
            result = self._admit(f)
            if before_commit:
                before_commit()
            return result

    def _admit(self, f):
        key = f.key()
        body = encode(asdict(f))
        add = self.db.execute
        current = self.one("SELECT body, conflict FROM revisions WHERE space=? AND task=? AND rev=?", key)
        existing = self.one("SELECT body FROM facts WHERE space=? AND sender=? AND eid=?",
                            (f.space, f.sender, f.eid))
        if existing and existing[0] == body:
            return "duplicate"

        def quarantine():
            add("UPDATE revisions SET conflict=1 WHERE space=? AND task=? AND rev=?", key)
            return "conflict"

        if not current:
            if f.kind != "dispatch" or existing:
                return "unbound"
            if self.one("SELECT 1 FROM revisions WHERE space=? AND "
                        "(dispatch=? OR (task=? AND (rev>=? OR session=?)))",
                        (f.space, f.dispatch, f.task, f.rev, f.session)):
                return "unbound"
            row = blank(f)
            add("INSERT INTO revisions VALUES(?,?,?,?,?,?,0)",
                (*key, f.dispatch, f.session, encode(row)))
        else:
            row = json.loads(current[0])
            if row["binding"] != [f.dispatch, f.worker, f.session]:
                return "unbound"
            if current[1] or existing or f.kind == "dispatch":
                return quarantine()
        clash = self.one("SELECT 1 FROM facts WHERE space=? AND task=? AND rev=? AND "
                         "(seq=? OR (parent_role=? AND parent=?))",
                         (*key, f.seq, f.parent_role, f.parent))
        if clash:
            return quarantine()
        if f.kind in ("work", "checkpoint") and self.one(
                "SELECT 1 FROM facts WHERE space=? AND task=? AND rev=? "
                "AND kind IN ('work','checkpoint') AND digest=?", (*key, f.artifact)):
            return quarantine()
        gap = f.seq > row["cursor"] + 1
        if gap and (self.one("SELECT count(*) FROM facts WHERE space=? AND task=? "
                             "AND waiting=1", key[:2])[0] >= 64 or
                    self.one("SELECT count(*) FROM facts WHERE space=? AND waiting=1", (f.space,))[0] >= 1024):
            return quarantine()
        # Roll back the entire newly contiguous prefix if a buffered edge
        # contradicts the accepted chain. Preserve the original pending facts.
        add("SAVEPOINT prefix")
        add("INSERT INTO facts VALUES(?,?,?,?,?,?,?,?,?,?,?,1)",
            (*key, f.seq, f.sender, f.eid, f.parent_role, f.parent, f.kind, f.artifact, body))
        add("INSERT INTO heads VALUES(?,?,1) ON CONFLICT(space,sender) DO UPDATE SET value=value+1",
            (f.space, f.sender))
        while True:
            at = (*key, row["cursor"]+1)
            candidate = self.one("SELECT body FROM facts WHERE space=? AND task=? AND rev=? AND seq=?", at)
            if not candidate:
                break
            if not apply(row, Fact(**json.loads(candidate[0]))):
                add("ROLLBACK TO prefix")
                add("RELEASE prefix")
                return quarantine()
            add("UPDATE facts SET waiting=0 WHERE space=? AND task=? AND rev=? AND seq=?", at)
        add("UPDATE revisions SET body=? WHERE space=? AND task=? AND rev=?", (encode(row), *key))
        add("RELEASE prefix")
        return "gap" if gap else "applied"

    def view(self, space, task, epoch, now, frontier, revision=None):
        if not all(ordinal(n) for n in (space, task)) or (revision is not None and not ordinal(revision)):
            return None
        # A single SELECT pins the projection and gap flag to one snapshot.
        row = self.one("""
           SELECT rev, body, conflict, EXISTS (
             SELECT 1 FROM facts f WHERE f.space=r.space AND f.task=r.task
              AND f.rev=r.rev AND f.waiting=1)
           FROM revisions r WHERE space=? AND task=? AND (rev=? OR ? IS NULL)
           ORDER BY rev DESC LIMIT 1
        """, (space, task, revision, revision))
        if not row:
            return None
        rev, body, conflict, gap = row
        data = json.loads(body)
        fresh = (all(ordinal(n) for n in (epoch, now, frontier)) and
                 data["at"][0] == epoch and data["at"][1] <= frontier <= now and now-frontier <= 5000)
        condition = "reconcile" if conflict or gap else "current" if fresh else "unknown"
        if data["delivery"] == "delivered":
            state = "delivered"
        elif data["hold"]:
            state = "held"
        else:
            state = data["activity"] or data["delivery"]
        ages = {k: age(data[k], epoch, now) if condition == "current" else None
                for k in ("queued", "ack", "progress", "checkpoint")}
        return dict(rev=rev, proxy=data["binding"][1], cursor=data["cursor"],
                    state=state, condition=condition, ages=ages,
                    **{k: data[k] for k in ("delivery", "activity", "hold", "dependency",
                       "artifact", "review", "pending", "build", "result")})


# The fixture encoder runs on trusted synthetic events, never arbitrary strings.
def chain(names, task=1, rev=1, space=1, session=None):
    events = []
    marker = 0
    ticket = task * 100_000 + rev
    session = session if session else ticket + 100
    result = ""
    for seq, name in enumerate(names.split(), 1):
        ref = dict(hold=9, release=9, wait=21, sleep=marker, review=72,
                   pending=8, **{"pass": 8, "fail": 8}).get(name, 0)
        eid = ticket * 10_000 + seq
        if name in ("work", "checkpoint"):
            marker = eid
        value = sha256(eid.to_bytes(8, "big")).hexdigest() if name in DIGEST else ""
        if name == "deliver":
            result = value
        if name in QUALITY:
            value = result
        parent = events[-1] if events else None
        events.append(Fact(space, task, rev, ticket, 99, session, seq, WRITERS[name],
                           eid, parent.sender if parent else 0, parent.eid if parent else 0,
                           name, 2, 100*seq, ref, value))
    return events


START = "dispatch receipt ack"
DONE = START + " work deliver"


class Replay(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.file = Path(self.temp.name) / "fixture.db"
        self.db = sqlite3.connect(self.file, isolation_level=None)
        self.addCleanup(self.db.close)
        self.log = Journal(self.db)

    def send(self, f, reply="applied"):
        self.assertEqual(self.log.offer(f, f.sender), reply)

    def send_all(self, facts):
        for f in facts:
            self.send(f)

    def see(self, task=1, rev=None, now=3000, space=1, epoch=2, frontier=2900):
        return self.log.view(space, task, epoch, now, frontier, rev)

    def count(self):
        return self.db.execute("SELECT count(*) FROM facts").fetchone()[0]

    def head(self):
        return self.db.execute("SELECT space,sender,value FROM heads ORDER BY 1,2").fetchall()

    def test_sixteen_original_traces(self):
        cases = [
            ("dispatch receipt receipt", "received"),
            ("dispatch ack", "dispatched"),
            (START+" checkpoint sleep", "asleep"),
            (START+" checkpoint wait", "waiting"),
            (START+" work", "active"),
            (START+" hold work", "held"),
            (START+" hold release", "acknowledged"),
            (START+" checkpoint deliver", "delivered"),
            (START+" work reassign old-deliver", "dispatched"),
            (START+" reassign prior-session-work", "dispatched"),
            ("dispatch receipt conflict-same-id", "received"),
            (START+" clock-reset", "acknowledged"),
            (START+" malformed-draft", "acknowledged"),
            (START+" work sleep wake", "acknowledged"),
            (START+" work checkpoint heartbeat", "active"),
            (DONE+" hold", "delivered"),
        ]
        for i, (description, expected) in enumerate(cases, 1):
            facts = chain(START+" work deliver", i)
            if i == 1:
                self.send_all(facts[:2])
                self.send(facts[1], "duplicate")
            elif i == 2:
                self.send(facts[0])
                self.send(facts[2], "gap")
            elif i == 6:
                held = chain(description, i)
                self.send_all(held[:-1])
                self.send(held[-1], "conflict")
            elif i in (9, 10):
                self.send_all(facts[:4 if i == 9 else 3])
                self.send(chain("dispatch", i, rev=2)[0])
                if i == 9:
                    self.send(facts[4])
                    self.assertEqual(self.see(i, 1)["state"], "delivered")
                else:
                    self.send(replace(facts[3], rev=2), "unbound")
            elif i == 11:
                self.send_all(facts[:2])
                self.send(replace(facts[1], tick=301), "conflict")
            elif i in (12, 13):
                self.send_all(facts[:3])
                if i == 13:
                    self.assertEqual(self.log.offer({**asdict(facts[3]), "draft": "fixture"}, 3), "invalid")
            elif i == 15:
                self.send_all(chain(START+" work checkpoint", i))
                self.send(replace(facts[4], kind="heartbeat"), "invalid")
            else:
                self.send_all(chain(description, i))
            v = self.see(i, epoch=3 if i == 12 else 2)
            self.assertEqual(v["state"], expected)
            self.assertEqual(v["condition"], "reconcile" if i in (2, 6, 11)
                             else "unknown" if i == 12 else "current")
            self.assertEqual(v["ages"]["progress"],
                             {3:2600, 4:2600, 5:2600, 8:2500, 14:2600,
                              15:2500, 16:2500}.get(i))
            if i in (1, 2, 9, 10, 11):
                self.assertEqual(v["cursor"], 2 if i in (1, 11) else 1)
            if i == 16:
                self.assertEqual(v["hold"], 9)
                self.assertTrue(v["artifact"])
            print("TRACE", i, description.replace(" ", ","), v["state"], v["condition"])
        self.assertEqual(len(cases), 16)

    def test_reordered_prefixes(self):
        # Every arrival order after dispatch, including parent edges in reverse.
        arrivals = 0
        for t, order in enumerate(permutations(range(1, 6)), 1):
            events = chain(START+" work checkpoint deliver", task=t)
            self.send(events[0])
            seen = {0}
            cursor = 1
            for j in order:
                self.send(events[j], "applied" if j == cursor else "gap")
                seen.add(j)
                while cursor in seen:
                    cursor += 1
                v = self.see(t)
                self.assertEqual(v["cursor"], cursor)
                self.assertEqual(v["condition"], "current" if len(seen) == cursor else "reconcile")
                mark = self.head()
                self.send(events[j], "duplicate")
                self.assertEqual(self.head(), mark)
                self.assertEqual(self.see(t), v)
                arrivals += 1
            self.assertEqual(self.see(t)["state"], "delivered")
        self.assertEqual(arrivals, 600)
        self.assertEqual(self.count(), sum(r[2] for r in self.head()))
        print("REORDER orders=120 events=600 duplicates=600")

    def test_rollback_and_reopen_at_every_prefix(self):
        class Crash(Exception):
            pass

        def crash():
            raise Crash()

        events = chain(START+" hold release work checkpoint sleep wake work deliver review pending pass")
        for offset, f in enumerate(events):
            before = self.see()
            cursors = self.head()
            with self.assertRaises(Crash):
                self.log.offer(f, f.sender, crash)
            self.assertEqual(self.see(), before)
            self.assertEqual(self.head(), cursors)
            self.assertEqual(self.count(), offset)
            new = sqlite3.connect(self.file, isolation_level=None)
            try:
                j = Journal(new)
                self.assertEqual(j.view(1, 1, 2, 3000, 2900), before)
                self.assertEqual(j.offer(f, f.sender), "applied")
                self.assertEqual(j.offer(f, f.sender), "duplicate")
            finally:
                new.close()
            self.assertEqual(self.see()["cursor"], offset + 1)
        self.assertEqual(self.see()["result"], "pass")
        self.assertEqual(len(events), 14)
        print("ROLLBACK prefixes=14 reopened=14")

    def test_uncommitted_gap_closure_cannot_be_seen(self):
        facts = chain(START+" work")
        self.send(facts[0])
        self.send(facts[2], "gap")
        self.send(facts[3], "gap")
        other = sqlite3.connect(self.file, isolation_level=None)
        self.addCleanup(other.close)
        reader = Journal(other)
        before = self.see()

        def read_inside():
            self.assertEqual(reader.view(1, 1, 2, 3000, 2900), before)
            raise RuntimeError("interrupted")

        with self.assertRaises(RuntimeError):
            self.log.offer(facts[1], 2, read_inside)
        self.assertEqual(self.see(), before)
        self.send(facts[1])
        self.assertEqual(reader.view(1, 1, 2, 3000, 2900)["state"], "active")

    def test_quality_preserves_last_completed_build(self):
        events = chain(DONE+" review pending pass pending fail")
        self.send_all(events[:8])
        first = self.see()
        self.send(replace(events[8], ref=9))
        v = self.see()
        self.assertEqual((v["review"], v["result"], v["build"], v["pending"]), (72, "pass", 8, 9))
        self.assertEqual(first["ages"], v["ages"])
        self.send(events[7], "duplicate")
        self.send(replace(events[9], ref=9))
        self.assertEqual(self.see()["result"], "fail")
        self.assertEqual(self.see()["pending"], 0)
        self.send(chain("dispatch", rev=2)[0])
        self.assertEqual(self.see(1, 1)["result"], "fail")
        self.assertEqual(self.see()["result"], "")
        for task, mode in enumerate(("artifact", "ref", "sender"), 2):
            actions = chain(DONE+" pending pass", task)
            self.send_all(actions[:-1])
            bad = replace(actions[-1], **{mode: {"artifact":"e"*64, "ref":5, "sender":5}[mode]})
            self.send(bad, "invalid" if mode == "sender" else "conflict")
            self.assertEqual(self.see(task)["result"], "")

    def test_wrong_incarnation_and_writer_never_gain_progress(self):
        events = chain(START+" work")
        self.send_all(events[:-1])
        present = self.see()
        for key in ("session", "worker", "dispatch", "rev", "task", "space"):
            self.send(replace(events[-1], **{key:321}), "unbound")
            self.assertEqual(self.see(), present)
        for origin in (0, 1, 2, 4, 5, 6, 7, 8, True, "3"):
            self.assertEqual(self.log.offer(events[-1], origin), "invalid")
        self.send(chain("dispatch", rev=2, session=events[0].session)[0], "unbound")
        self.send(replace(events[0], rev=2, eid=91, session=93), "unbound")
        self.assertEqual(self.count(), 3)
        self.assertIsNone(self.see(rev=2))
        self.send(events[-1])

    def test_conflicts_preserve_previous_projection(self):
        for task, tail in enumerate(("work work", "work checkpoint", "hold release", "work sleep",
                                     "work deliver work", "wait wake", "work hold release hold"), 1):
            events = chain(START+" "+tail, task)
            self.send_all(events[:-1])
            cur = events[-1]
            if task == 1:
                cur = replace(cur, parent=events[1].eid, parent_role=events[1].sender)
            elif task == 2:
                cur = replace(cur, artifact=events[-2].artifact)
            elif task in (3, 4):
                cur = replace(cur, ref=17)
            before = self.see(task)
            size = self.count()
            self.send(cur, "conflict")
            self.assertEqual(size, self.count())
            after = self.see(task)
            self.assertEqual(after["condition"], "reconcile")
            self.assertEqual(after["state"], before["state"])
            self.assertEqual(after["cursor"], before["cursor"])
            self.assertTrue(all(v is None for v in after["ages"].values()))
        self.assertEqual(task, 7)

    def test_buffered_invalid_parent_rolls_back_contiguous_prefix(self):
        events = chain(START+" work")
        self.send(events[0])
        self.send(replace(events[3], parent=29), "gap")
        self.send(events[2], "gap")
        v = self.see()
        self.send(events[1], "conflict")
        self.assertEqual(v, self.see())
        self.assertEqual(self.count(), 3)
        self.assertNotIn(2, [row[1] for row in self.head()])

    def test_separate_space_and_gap_caps(self):
        for n in range(1, 17):
            seq = chain(START+" work"*64, n)
            self.send(seq[0])
            for f in seq[2:66]:
                self.send(f, "gap")
        self.assertEqual(self.count(), 1040)
        other = chain(START, task=17)
        self.send(other[0])
        self.send(other[2], "conflict")
        self.send(chain("dispatch", task=17, space=2)[0])
        self.send(chain(START, task=17, space=2)[2], "gap")
        self.assertEqual(self.see(17, space=2)["condition"], "reconcile")
        # Even at the office cap, a missing predecessor is allowed through.
        self.send(chain(START, task=2)[1])
        self.assertEqual(self.see(2, now=8000, frontier=7999)["cursor"], 66)
        extra = chain(START, rev=2)
        self.send(extra[0])
        self.send(extra[2], "conflict")
        self.assertEqual(self.see()["cursor"], 1)
        self.assertEqual(self.see()["condition"], "reconcile")
        self.assertEqual(self.see(rev=1)["cursor"], 1)
        print("LIMITS per_task=64 per_space=1024 gap_closure=66 independent_space=1")

    def test_time_and_liveness_never_forge_progress(self):
        events = chain(START+" work checkpoint wait work")
        self.send_all(events[:-1])
        a = self.see()
        self.assertEqual(a["ages"], dict(queued=2900, ack=2700, checkpoint=2500, progress=2500))
        self.assertEqual(a["dependency"], 21)
        for alter in (dict(frontier=599), dict(frontier=3001), dict(epoch=3),
                      dict(now=7901), dict(now=True), dict(frontier=None)):
            row = self.see(**alter)
            self.assertTrue(all(v is None for v in row["ages"].values()))
        self.assertEqual(self.see(now=7900)["ages"]["progress"], 7400)
        self.send(replace(events[-1], epoch=3, tick=2))
        self.assertEqual(self.see(epoch=3)["ages"],
                         dict(queued=None, ack=None, checkpoint=None, progress=2998))
        self.assertEqual(self.see(epoch=3)["dependency"], 0)

    def test_input_is_closed_and_content_free(self):
        f = chain("dispatch")[0]
        bad = [replace(f, **{key: value}) for key in
               ("space", "task", "rev", "dispatch", "worker", "session", "seq",
                "sender", "eid", "epoch", "tick")
               for value in (-1, 0, True, 2**63, "draft-body", None)]
        for key in ("kind", "parent", "parent_role", "artifact", "ref"):
            bad.append(replace(f, **{key:"draft-body"}))
        for broken in bad:
            self.assertEqual(self.log.offer(broken, 1), "invalid")
        self.assertEqual(self.log.offer(replace(f, sender=True), True), "invalid")
        self.assertEqual(self.log.offer(asdict(f), 1), "invalid")
        self.assertEqual(self.count(), 0)
        self.assertEqual(self.head(), [])
        self.assertNotIn(b"draft-body", self.file.read_bytes())
        self.assertIsNone(self.see())
        self.assertEqual(len(bad), 71)
        print("SHAPE refused=73 indexed=0")

    def test_clock_rewind_and_stale_revision_do_not_merge(self):
        events = chain(START+" work wait")
        self.send_all(events[:-1])
        self.send(chain("dispatch", rev=2)[0])
        self.send(replace(events[4], tick=99), "conflict")
        self.assertEqual(self.see(rev=1)["condition"], "reconcile")
        self.assertEqual(self.see()["state"], "dispatched")
        self.assertEqual(self.see()["condition"], "current")
        self.send(chain("dispatch", rev=4)[0])
        self.send(chain("dispatch", rev=3)[0], "unbound")
        self.assertEqual(self.see()["rev"], 4)


if __name__ == "__main__":
    unittest.main(verbosity=2)
