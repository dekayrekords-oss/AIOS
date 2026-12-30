"""Offline recovery for one already-authorized, decrypted Notes image.

Python 3.10+ on a POSIX host. Requires a trusted whole-image SHA-256 and an
expected owner and slot supplied out of band. Does not authenticate an operator.
No discovery, mounting, in-place repair, input from devices or network access.

Preview: python3 -I -B notes_recover.py image --owner 7 --index 8 --sha256 HASH
Export:  add --output /private/empty/folder/draft.txt
Use the pin of the latest trusted copy. An old pin cannot detect a newer copy.
The destination must be a private directory under exclusive operator control.
"""
import argparse
import contextlib
import fcntl
import hashlib
import json
import os
import re
import secrets
import stat
import struct
import sys
import unicodedata
import zlib
from dataclasses import dataclass

LIMIT = 3584
DRAFT = 8
IMAGE = 19 * 512
OPEN = os.O_CLOEXEC | os.O_NOFOLLOW | os.O_NONBLOCK
MAX_ID = 2**64 - 1


class Refused(ValueError):
    """Fixed message only. Never add untrusted text or a path."""


class Uncertain(Refused):
    """Complete data may be visible. Reconcile by name and digest."""


def need(value, message="invalid record"):
    if not value:
        raise Refused(message)


def digest(data):
    return hashlib.sha256(data).hexdigest()


def valid_text(data):
    need(type(data) is bytes and len(data) <= LIMIT, "size limit")
    try:
        text = data.decode("utf-8")
    except UnicodeError:
        raise Refused("invalid UTF8") from None
    need(all(c in "\r\n\t" or unicodedata.category(c) != "Cc" for c in text), "control character")
    return text


def leaf(name):
    need(type(name) is str and 1 <= len(name) <= 255, "invalid name")
    need(not any(unicodedata.category(c)[0] == "C" for c in name), "invalid name")
    need(len(name.encode()) <= 255, "name too long")
    key = unicodedata.normalize("NFKC", name).casefold()
    key = unicodedata.normalize("NFKC", key)
    for part in name, key:
        need(part and part == part.strip() and not part.startswith(".")
             and not part.endswith(".") and not set('/\\:*?"<>|').intersection(part), "invalid name")
        need(not any(unicodedata.category(c) in {"Zl","Zp"} for c in part), "invalid name")
    need(not re.fullmatch(r"(con|aux|prn|nul|com[0-9]|lpt[0-9])", key.split(".")[0].rstrip()), "reserved name")
    return key


@dataclass(frozen=True)
class Recovery:
    generation: int
    data: bytes

    def preview(self):
        return dict(bytes=len(self.data), generation=self.generation, sha256=digest(self.data))


def inner(buf, owner, index, generation):
    change = None
    if buf.startswith(b"MEOWED01"):
        need(index != DRAFT and len(buf) >= 31)
        _, op, parent, review, pos, count, old = struct.unpack_from("<8sBQQHHH", buf)
        need(op in (1, 2) and parent and review and parent + 1 == generation)
        need(old <= 512 and count <= 512 and 31 + old <= len(buf))
        previous = buf[31:31+old]
        valid_text(previous)
        change = pos, count, previous
        buf = buf[31+old:]
    need(len(buf) >= 25)
    magic, who, volume, slot, present, n = struct.unpack_from("<6sQQBBB", buf)
    need(magic == b"NOTE01" and volume == 17 and slot == index and who == owner, "different object")
    need(present <= 1 and len(buf) >= 25 + n)
    if not present:
        need(len(buf) == 25 and not n and change is None)
        return None, None
    name, data = buf[25:25+n], buf[25+n:]
    need((index == DRAFT) == (not name))
    if name:
        leaf(valid_text(name))
    valid_text(data)
    if change is None:
        return (name, data), None
    pos, count, old = change
    need(pos+count <= len(data))
    valid_text(data[:pos])
    valid_text(data[pos:pos+count])
    prior = data[:pos] + old + data[pos+count:]
    valid_text(prior)
    need(prior != data)
    return (name, data), (name, prior)


def decode(image, pin, owner, index):
    need(type(image) is bytes and len(image) == IMAGE and digest(image) == pin, "image mismatch")
    need(type(owner) is int and 0 < owner <= MAX_ID and type(index) is int and 0 <= index <= DRAFT)
    need(image[-512:] == b"c"*512)
    versions = []
    for slot in (0, 1):
        h = image[slot*512:(slot+1)*512]
        if h == bytes(512):
            continue
        magic, gen, tx, size, check, used, physical, tag = struct.unpack_from("<8sQQIIBBI", h)
        need(magic == b"MEOFILE1" and physical == slot == tx % 2 and gen == tx+1)
        need(used == 1 and 25 <= size <= 4096 and tag == zlib.crc32(h[:34]))
        need(h[38:] == bytes(473)+b"\xa9")
        offset = (2+8*slot)*512
        data = image[offset:offset+size]
        need(zlib.crc32(data) == check)
        versions.append((gen, *inner(data, owner, index, gen)))
    versions.sort(key=lambda v: v[0])
    need(versions)
    gen, value, inverse = versions[-1]
    if len(versions) == 1:
        need(gen == 1)
    else:
        need(versions[0][0]+1 == gen)
        if inverse is not None:
            need(versions[0][1] == inverse)
    need(value is not None, "no recoverable entry")
    return Recovery(gen, value[1])


@contextlib.contextmanager
def parent(path):
    raw = os.fspath(path)
    need(type(raw) is str and raw and not raw.endswith("/"), "invalid path")
    pieces = raw.split("/")
    name = pieces.pop()
    need(name not in (".", ".."))
    options = os.O_RDONLY | os.O_DIRECTORY | OPEN
    fd = os.open("/" if raw.startswith("/") else ".", options)
    try:
        for part in pieces:
            if part in ("", "."):
                continue
            need(part != "..", "parent traversal")
            nxt = os.open(part, options, dir_fd=fd)
            os.close(fd)
            fd = nxt
        yield fd, name
    finally:
        os.close(fd)


def identity(meta):
    need(stat.S_ISREG(meta.st_mode) and meta.st_nlink == 1, "not a single regular file")
    return meta.st_dev, meta.st_ino, meta.st_size, meta.st_mtime_ns, meta.st_ctime_ns


def read_selected(path, maximum=IMAGE):
    with parent(path) as (folder, name):
        def current():
            return identity(os.stat(name, dir_fd=folder, follow_symlinks=False))
        baseline = current()
        need(0 <= baseline[2] <= maximum, "invalid length")
        fd = os.open(name, OPEN | os.O_RDONLY, dir_fd=folder)
        try:
            need(identity(os.fstat(fd)) == baseline)
            raw = os.pread(fd, maximum+1, 0)
            need(len(raw) == baseline[2] and identity(os.fstat(fd)) == current() == baseline)
            return raw
        finally:
            os.close(fd)


def publish(path, data, *, check=lambda step: None, write=os.write):
    """Link the verified inode once. Never open an existing output for writing."""
    valid_text(data)
    with parent(path) as (folder, name):
        key = leaf(name)
        meta = os.fstat(folder)
        need(meta.st_uid == os.geteuid() and stat.S_IMODE(meta.st_mode) == 0o700, "private directory required")
        fcntl.flock(folder, fcntl.LOCK_EX)
        temporary = ".recover-" + secrets.token_hex(16)

        def free():
            for other in os.listdir(folder):
                if other != temporary:
                    need(leaf(other) != key, "occupied name")
        free()
        fd = os.open(temporary, OPEN | os.O_EXCL | os.O_CREAT | os.O_RDWR, 0o600, dir_fd=folder)
        original = os.fstat(fd)
        linked = False

        def selected():
            current = os.stat(temporary, dir_fd=folder, follow_symlinks=False)
            return os.path.samestat(original, current)
        try:
            need(stat.S_IMODE(original.st_mode) == 0o600)
            check("created")
            pos = 0
            while pos < len(data):
                chunk = data[pos:pos+512]
                n = write(fd, chunk)
                need(type(n) is int and 0 < n <= len(chunk), "short write")
                pos += n
                check("piece")
            os.fsync(fd)
            check("flushed")
            need(os.pread(fd, LIMIT+1, 0) == data and os.fstat(fd).st_nlink == 1, "readback failed")
            check("verified")
            free()
            need(selected() and os.fstat(fd).st_nlink == 1, "staging identity changed")
            os.link(temporary, name, src_dir_fd=folder, dst_dir_fd=folder, follow_symlinks=False)
            linked = True
            check("linked")
            need(os.path.samestat(original, os.stat(name, dir_fd=folder, follow_symlinks=False)))
            need(selected() and os.pread(fd, LIMIT+1, 0) == data, "output changed")
            os.unlink(temporary, dir_fd=folder)
            os.fsync(folder)
            check("directory")
            need(os.fstat(fd).st_nlink == 1)
        except (OSError, Refused):
            if linked:
                raise Uncertain("check output digest before continuing") from None
            raise
        finally:
            try:
                try:
                    if selected():
                        os.unlink(temporary, dir_fd=folder)
                except FileNotFoundError:
                    pass
            finally:
                os.close(fd)
        return digest(data)


def main():
    p = argparse.ArgumentParser(description="Recover an approved MEOW OS Notes image offline.")
    p.add_argument("source")
    p.add_argument("--owner", required=True, type=int)
    p.add_argument("--index", required=True, type=int)
    p.add_argument("--sha256", required=True)
    p.add_argument("--output")
    args = p.parse_args()
    try:
        page = decode(read_selected(args.source), args.sha256, args.owner, args.index)
        if args.output is not None:
            publish(args.output, page.data)
        print(json.dumps(dict(page.preview(), exported=args.output is not None), sort_keys=True))
    except Uncertain:
        print("Publication uncertain. Verify the destination before retrying.", file=sys.stderr)
        return 3
    except (OSError, Refused, UnicodeError):
        print("Recovery refused. Check source, owner, index, hash and destination.", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
