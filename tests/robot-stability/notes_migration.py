"""Offline preview and lossless trash in a private recovery workspace.

The archive is deliberately separate from the guest and contains plaintext.
The caller supplies an authorized account, an exact previous checkpoint and
a private output directory. Keep pins and backups outside the recovery copy.
"""
import base64
import importlib.util
import json
import sys
import threading
from dataclasses import dataclass
from pathlib import Path

spec = importlib.util.spec_from_file_location("notes_recover", Path(__file__).with_name("notes_recover.py"))
recover = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = recover
spec.loader.exec_module(recover)
need, digest, leaf, valid_text = recover.need, recover.digest, recover.leaf, recover.valid_text
Refused = recover.Refused


@dataclass(frozen=True)
class Item:
    uid: int
    name: str
    data: bytes
    trashed: bool

    def encoded(self):
        return [self.uid, self.name, base64.b64encode(self.data).decode("ascii"), self.trashed, digest(self.data)]


@dataclass(frozen=True)
class Card:
    action: str
    name: str
    size: int
    sha256: str
    head: str
    item: int
    sample: str


class Archive:
    """Single-purpose trusted broker, never a guest-supplied authority.

    Each owner session gets a fresh instance. A preview is consumed on every
    attempt. Checkpoint bytes are handed back to the caller for sealed storage.
    """
    def __init__(self, user):
        need(type(user) is int and 0 < user <= recover.MAX_ID)
        self._user = user
        self._lock = threading.Lock()
        self._state = (0, ())
        self._pending = None

    def _snapshot(self, state):
        rev, entries = state
        return json.dumps(["MRC1", self._user, rev, [r.encoded() for r in entries]],
                          ensure_ascii=True, separators=(",", ":")).encode("ascii")

    def checkpoint(self):
        with self._lock:
            return self._snapshot(self._state)

    @classmethod
    def open(cls, user, data, expected):
        result = cls(user)
        need(type(data) is bytes and 0 < len(data) <= 256*1024 and digest(data) == expected, "checkpoint pin")
        try:
            version, account, rev, raw = json.loads(data)
            need(version == "MRC1" and type(account) is int and account == user)
            need(type(rev) is int and type(raw) is list and len(raw) <= 32 and len(raw) <= rev <= recover.MAX_ID)
            seen = set()
            entries = []
            for i, (uid, name, payload, deleted, val) in enumerate(raw, 1):
                need(type(uid) is int and uid == i and type(deleted) is bool and type(payload) is str)
                content = base64.b64decode(payload, validate=True)
                valid_text(content)
                need(val == digest(content))
                key = leaf(name)
                if not deleted:
                    need(key not in seen, "name collision")
                    seen.add(key)
                entries.append(Item(uid, name, content, deleted))
            result._state = rev, tuple(entries)
            need(result.checkpoint() == data, "noncanonical archive")
        except (ValueError, TypeError, UnicodeError, RecursionError):
            raise Refused("archive rejected") from None
        return result

    def list(self, trash=False):
        with self._lock:
            return [(e.uid, e.name, len(e.data), digest(e.data)) for e in self._state[1] if e.trashed is trash]

    def _item(self, uid):
        entries = self._state[1]
        need(type(uid) is int and 1 <= uid <= len(entries), "no such item")
        return entries[uid-1]

    def _prepare(self, action, change):
        key = leaf(change.name)
        sample = valid_text(change.data)
        rev, entries = self._state
        need(rev < recover.MAX_ID and change.uid <= 32, "archive full")
        if not change.trashed:
            need(not any(leaf(e.name) == key for e in entries if not e.trashed), "name collision")
        ticket = Card(action, change.name, len(change.data), digest(change.data),
                      digest(self._snapshot(self._state)), change.uid, ascii(sample[:120]))
        self._pending = ticket, change
        return ticket

    def preview_import(self, name, data):
        with self._lock:
            self._pending = None
            return self._prepare("import", Item(len(self._state[1])+1, name, data, False))

    def preview_trash(self, uid):
        with self._lock:
            self._pending = None
            old = self._item(uid)
            need(not old.trashed)
            return self._prepare("trash", Item(uid, old.name, old.data, True))

    def preview_restore(self, uid, new_name=None):
        with self._lock:
            self._pending = None
            old = self._item(uid)
            need(old.trashed)
            return self._prepare("restore", Item(uid, old.name if new_name is None else new_name, old.data, False))

    def cancel(self):
        with self._lock:
            self._pending = None

    def confirm(self, ticket, *, limit=256*1024, stop=None):
        """Called after a trusted affirmative choice. Return the new head digest."""
        with self._lock:
            pending, self._pending = self._pending, None
            need(pending and ticket is pending[0], "renew preview")
            change = pending[1]
            rev, entries = self._state
            need(ticket.head == digest(self._snapshot(self._state)), "head changed")
            next_state = (rev+1, entries[:change.uid-1]+(change,)+entries[change.uid:])
            raw = self._snapshot(next_state)
            need(type(limit) is int and len(raw) <= limit and stop != "encoded", "short archive")
            again = Archive.open(self._user, raw, digest(raw))
            need(again._state == next_state and stop != "validated", "interrupted")
            self._state = next_state
            if stop == "published":
                raise recover.Uncertain("compare checkpoint before continuing")
            return digest(raw)

    def export(self, uid, expected_head, path, **kwargs):
        with self._lock:
            need(digest(self._snapshot(self._state)) == expected_head, "stale export")
            item = self._item(uid)
            need(not item.trashed, "restore before export")
            return recover.publish(path, item.data, **kwargs)


if __name__ == "__main__":
    import os
    import stat
    import struct
    import tempfile
    import unittest
    import zlib
    from dataclasses import replace

    home = Path(os.environ["CARGO_TARGET_DIR"])/("recovery-checked" if __debug__ else "recovery-optimized")
    SAMPLE = "Field notes\r\nCaf\u00e9 / \u754c / \U0001f43e\nSecond line\t7\n".encode()
    SOURCE = recover.read_selected(home/"draft.disk")

    class Checks(unittest.TestCase):
        def tmp(self):
            t = tempfile.TemporaryDirectory(dir=home)
            self.addCleanup(t.cleanup)
            return Path(t.name)

        def test_round_trip(self):
            raw = recover.read_selected(home/"exported"/"Draft.txt", recover.LIMIT)
            self.assertEqual(raw, SAMPLE)
            a = Archive(54)
            blank = a.checkpoint()
            plan = a.preview_import("Recovery.txt", raw)
            self.assertEqual(a.checkpoint(), blank)
            self.assertEqual((plan.name, plan.size, plan.sha256), ("Recovery.txt", len(raw), digest(raw)))
            self.assertIn("Caf", plan.sample)
            head = a.confirm(plan)
            a = Archive.open(54, a.checkpoint(), head)
            a.confirm(a.preview_trash(1))
            self.assertEqual(a.list(), [])
            self.assertEqual(a.list(True)[0][3], plan.sha256)
            with self.assertRaises(Refused):
                a.export(1, digest(a.checkpoint()), home/"blocked.txt")
            head = a.confirm(a.preview_restore(1))
            b = Archive.open(54, a.checkpoint(), head)
            self.assertEqual(b.export(1, head, home/"returned"/"Recovery.txt"), digest(raw))
            self.assertEqual(b.list(), [(1, "Recovery.txt", len(raw), digest(raw))])

        def test_owner_and_newest_version(self):
            held = recover.read_selected(home/"draft.disk")
            self.assertEqual(recover.decode(held, digest(held), 31, 8), recover.Recovery(3, SAMPLE))
            for user, slot, sha in [(30,8,digest(held)),(31,0,digest(held)),(31,8,"0"*64),(True,8,digest(held))]:
                with self.assertRaises(Refused):
                    recover.decode(held, sha, user, slot)
            for name in ["prior", "cleared"]:
                missing = recover.read_selected(home/(name+".disk"))
                with self.assertRaises(Refused):
                    recover.decode(missing, digest(missing), 31, 8)
            doc = recover.read_selected(home/"source.disk")
            self.assertEqual(recover.decode(doc, digest(doc), 31, 0).data, b"stable document")
            self.assertEqual(stat.S_IMODE((home/"draft.disk").stat().st_mode), 0o400)

        def test_torn_or_modified_image(self):
            for pos in range(len(SOURCE)):
                changed = SOURCE[:pos]+bytes([SOURCE[pos]^1])+SOURCE[pos+1:]
                with self.assertRaises(Refused):
                    recover.decode(changed, digest(SOURCE), 31, 8)
            for pos in list(range(1024))+list(range(1024,1024+25+len(SAMPLE)))+[5120, 9727]:
                changed = SOURCE[:pos]+bytes([SOURCE[pos]^1])+SOURCE[pos+1:]
                with self.assertRaises(Refused):
                    recover.decode(changed, digest(changed), 31, 8)
            for n in (0, 1, 38, 511, 512, 1024, 9727, 9729):
                shorter = (SOURCE+b"x")[:n]
                with self.assertRaises(Refused):
                    recover.decode(shorter, digest(shorter), 31, 8)

        def test_invalid_but_checksummed(self):
            def rewrite(offset, fmt, value):
                a = bytearray(SOURCE)
                struct.pack_into(fmt, a, offset, value)
                n, = struct.unpack_from("<I", a, 24)
                struct.pack_into("<I", a, 28, zlib.crc32(a[1024:1024+n]))
                struct.pack_into("<I", a, 34, zlib.crc32(a[:34]))
                return bytes(a)
            for offset, fmt, value in [(8,"Q",1),(16,"Q",4),(32,"B",0),(33,"B",1),(1030,"Q",32),
                                        (1038,"Q",18),(1046,"B",9),(1047,"B",0),(1048,"B",1),
                                        (1049,"B",255),(1049,"B",0)]:
                packet = rewrite(offset, "<"+fmt, value)
                with self.assertRaises(Refused):
                    recover.decode(packet, digest(packet), 31, 8)
            for slot in [0, 512]:
                a = bytearray(SOURCE)
                a[slot:slot+512] = bytes(512)
                with self.assertRaises(Refused):
                    recover.decode(bytes(a), digest(a), 31, 8)

        def test_collision_and_untrash_rename(self):
            for left, right in [("F\u00f8lder","f\u00f8LDER"),("Caf\u00e9","Cafe\u0301"),
                                ("Stra\u00dfe","STRASSE"),("\uff21","a"),("\u03c2","\u03c3"),
                                ("\ufb03","FFI"),("K","\u212a"),("foo 1","FOO\u00a01")]:
                a = Archive(1)
                a.confirm(a.preview_import(left,b"one"))
                first = a.checkpoint()
                with self.assertRaises(Refused):
                    a.preview_import(right,b"two")
                self.assertEqual(a.checkpoint(), first)
                a.confirm(a.preview_trash(1))
                a.confirm(a.preview_import(right,b"two"))
                head = a.checkpoint()
                with self.assertRaises(Refused):
                    a.preview_restore(1)
                self.assertEqual(a.checkpoint(),head)
                a.confirm(a.preview_restore(1,"restored.txt"))
                self.assertEqual([i[-1] for i in a.list()], [digest(b"one"),digest(b"two")])

        def test_unsafe_names_and_encoding(self):
            a = Archive(1)
            for name in ["", ".", "..", ".draft", " foo", "foo.", "foo ", "x/y", "x\\y", "p:q",
                         "a\u202eb", "\uff0e\uff0e", "COM1.cfg", "aux ", "\uff0f", "nul.txt", "NUL .bin",
                         "a\u200bb", "\u2028","\x00","a\n","a"*256,"\U0001f408"*64,"\ud800"]:
                with self.assertRaises(Refused):
                    a.preview_import(name,SAMPLE)
            for data in [b"\xff", b"\0", b"a"*3585, b"\x7f", b"\xc0\x80", bytearray(SAMPLE), None]:
                with self.assertRaises(Refused):
                    a.preview_import("data",data)
            a.confirm(a.preview_import("a"*255, b""))
            a.confirm(a.preview_import("b", b"x"*3584))
            self.assertEqual([r[2] for r in a.list()],[0,3584])

        def test_consumed_canceled_and_changed(self):
            a = Archive(1)
            p = a.preview_import("one", SAMPLE)
            a.cancel()
            with self.assertRaises(Refused):
                a.confirm(p)
            p = a.preview_import("one", SAMPLE)
            with self.assertRaises(Refused):
                a.confirm(replace(p))
            with self.assertRaises(Refused):
                a.confirm(p)
            p = a.preview_import("one", SAMPLE)
            a.preview_import("two", b"other")
            with self.assertRaises(Refused):
                a.confirm(p)
            b = Archive(2)
            p = a.preview_import("one", SAMPLE)
            b.preview_import("one", SAMPLE)
            with self.assertRaises(Refused):
                b.confirm(p)
            head = a.confirm(p)
            with self.assertRaises(Refused):
                a.confirm(p)
            a.confirm(a.preview_trash(1))
            a.confirm(a.preview_restore(1))
            with self.assertRaises(Refused):
                a.export(1, head, self.tmp()/"no.txt")
            self.assertEqual(len(a.list()),1)
            self.assertEqual(b.list(),[])

        def test_reopen_requires_exact_owner_and_pin(self):
            a = Archive(7)
            pin = a.confirm(a.preview_import("ok.txt", SAMPLE))
            snap = a.checkpoint()
            with self.assertRaises(Refused):
                Archive.open(8,snap,pin)
            a.confirm(a.preview_trash(1))
            with self.assertRaises(Refused):
                Archive.open(7,a.checkpoint(),pin)
            for forged in [snap+b" ",snap.replace(b"ok.txt",b"new.txt"),snap[:-1],snap.replace(b"MRC1",b"MRC2")]:
                with self.assertRaises(Refused):
                    Archive.open(7,forged,pin)
            bad = json.loads(snap)
            bad[3][0][4] = digest(b"wrong")
            raw = json.dumps(bad,separators=(",",":")).encode()
            with self.assertRaises(Refused):
                Archive.open(7,raw,digest(raw))

        def test_interrupted_catalog_changes(self):
            for op in ("import","trash","restore"):
                for stage in ("encoded","validated","published","short"):
                    a = Archive(1)
                    if op == "import":
                        ticket = a.preview_import("n",SAMPLE)
                    else:
                        a.confirm(a.preview_import("n",SAMPLE))
                        if op == "trash":
                            ticket = a.preview_trash(1)
                        else:
                            a.confirm(a.preview_trash(1))
                            ticket = a.preview_restore(1)
                    old = a.checkpoint()
                    with self.assertRaises(recover.Uncertain if stage == "published" else Refused):
                        a.confirm(ticket,limit=1 if stage == "short" else 10000,stop=stage)
                    new = a.checkpoint()
                    self.assertEqual(new == old, stage != "published")
                    fresh = Archive.open(1,new,digest(new))
                    if stage == "published":
                        self.assertEqual(fresh.list(trash=op=="trash")[0][-1],digest(SAMPLE))
                    with self.assertRaises(Refused):
                        a.confirm(ticket)

        def test_every_export_stage_and_short_write(self):
            data = (bytes(range(32,96))*56)
            self.assertEqual(len(data),3584)
            expected = ["created"]+["piece"]*7+["flushed","verified","linked","directory"]
            for idx in range(len(expected)):
                dest = self.tmp()/"new.txt"
                seen = []
                def fail(event):
                    seen.append(event)
                    if len(seen) == idx+1:
                        raise OSError("simulated cut")
                post = expected[idx] in ("linked","directory")
                with self.assertRaises(recover.Uncertain if post else OSError):
                    recover.publish(dest,data,check=fail)
                self.assertEqual(seen,expected[:idx+1])
                self.assertEqual(sorted(dest.parent.iterdir()),[dest] if post else [])
                if post:
                    self.assertEqual(recover.read_selected(dest),data)
            dest = self.tmp()/"short.txt"
            with self.assertRaises(Refused):
                recover.publish(dest,data,write=lambda fd,part: 0)
            self.assertFalse(dest.exists())
            with self.assertRaises(Refused):
                recover.publish(dest,data,write=lambda fd,part:len(part))
            self.assertFalse(dest.exists())
            recover.publish(dest,data,write=lambda fd,part:os.write(fd,part[:7]))
            self.assertEqual(recover.read_selected(dest),data)
            self.assertEqual(stat.S_IMODE(dest.stat().st_mode),0o600)

        def test_no_overwrite_links_or_paths(self):
            root = self.tmp()
            original = root/"Caf\u00e9"
            original.write_bytes(b"keep")
            for target in [original,root/"cafe\u0301",root/".."/"new",root/".hidden"]:
                with self.assertRaises(Refused):
                    recover.publish(target,SAMPLE)
            link = root/"link"
            link.symlink_to(original)
            with self.assertRaises(Refused):
                recover.read_selected(link)
            with self.assertRaises(Refused):
                recover.publish(link,SAMPLE)
            self.assertTrue(link.is_symlink())
            self.assertEqual(original.read_bytes(),b"keep")
            hard = root/"alias"
            os.link(original,hard)
            with self.assertRaises(Refused):
                recover.read_selected(original)
            nested = root/"subdir"
            nested.symlink_to(root, target_is_directory=True)
            with self.assertRaises(OSError):
                recover.publish(nested/"blocked",SAMPLE)
            self.assertFalse((root/"blocked").exists())
            other = self.tmp()
            other.chmod(0o750)
            with self.assertRaises(Refused):
                recover.publish(other/"not-private",SAMPLE)
            self.assertEqual(recover.read_selected(home/"draft.disk"),SOURCE)

        def test_competing_publication_and_quota(self):
            dest = self.tmp()/"report.txt"
            def rival(stage):
                if stage == "verified":
                    dest.write_bytes(b"already here")
            with self.assertRaises(Refused):
                recover.publish(dest,SAMPLE,check=rival)
            self.assertEqual(dest.read_bytes(),b"already here")
            self.assertEqual(list(dest.parent.iterdir()),[dest])
            a = Archive(1)
            for i in range(32):
                a.confirm(a.preview_import("n"+str(i), b"x"*3584))
            before = a.checkpoint()
            with self.assertRaises(Refused):
                a.preview_import("overflow",SAMPLE)
            self.assertEqual(a.checkpoint(),before)
            a.confirm(a.preview_trash(32))
            a.confirm(a.preview_restore(32))
            self.assertEqual(len(a.list()),32)
            self.assertEqual(Archive.open(1,a.checkpoint(),digest(a.checkpoint())).list(),a.list())


        def test_cli_pin_and_destination_refusals(self):
            import contextlib
            import io
            from unittest.mock import patch
            loc = self.tmp()/"existing.txt"
            loc.write_bytes(b"original")
            for pin, owner, slot, out in [(digest(SOURCE),31,8,loc), ("0"*64,31,8,loc),
                                           (digest(SOURCE),32,8,None),(digest(SOURCE),31,7,None)]:
                args = ["notes_recover",str(home/"draft.disk"),"--sha256",pin,"--owner",str(owner),
                        "--index",str(slot)] + (["--output",str(out)] if out else [])
                err, log = io.StringIO(), io.StringIO()
                with patch.object(sys,"argv",args), contextlib.redirect_stderr(err), contextlib.redirect_stdout(log):
                    self.assertEqual(recover.main(),2)
                self.assertEqual(log.getvalue(),"")
                self.assertEqual(err.getvalue(),"Recovery refused. Check source, owner, index, hash and destination.\n")
                self.assertEqual(loc.read_bytes(),b"original")

        def test_inverse_bound_to_actual_sibling(self):
            # Build a reviewed record over the genuine initial Rust export.
            base = recover.read_selected(home/"source.disk")
            def envelope(old):
                raw = bytearray(base)
                record = struct.pack("<8sBQQHHH",b"MEOWED01",1,1,17,0,5,len(old))+old
                record += struct.pack("<6sQQBBB",b"NOTE01",31,17,0,1,10)+b"source.txtfresh document"
                raw[5120:5120+len(record)] = record
                header = struct.pack("<8sQQIIBB",b"MEOFILE1",2,1,len(record),zlib.crc32(record),1,1)
                raw[512:550] = header+struct.pack("<I",zlib.crc32(header))
                raw[1023] = 0xa9
                return bytes(raw)
            valid = envelope(b"stable")
            self.assertEqual(recover.decode(valid,digest(valid),31,0).data,b"fresh document")
            for spoof in [b"stale",b"x"*513,b"\xff"]:
                wrong = envelope(spoof)
                with self.assertRaises(Refused):
                    recover.decode(wrong,digest(wrong),31,0)

    unittest.main(verbosity=2)
