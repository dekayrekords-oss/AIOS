"""Read the lab's virtual display without doing synchronous PPM conversion in QMP.

Use the emulator's reverse RFB connection. No TCP, guest network, listening
QEMU server, input events, clipboard, scaling or lossy encodings. Background updates are
discarded. Only an independently requested full screen can be evidence.
"""
import contextlib
import os
import queue
import socket
import stat
import struct
import threading
import time

import runner as core

SIZE = (1280, 800)
VERSION = b"RFB 003.008\n"
PIXEL = struct.pack(">BBBBHHHBBB3x", 32, 24, 0, 1, 255, 255, 255, 16, 8, 0)
UPDATE = struct.pack(">BBHHHH", 3, 0, 0, 0, *SIZE)


def receive(conn, size):
    buf = bytearray(size)
    view = memoryview(buf)
    while view:
        n = conn.recv_into(view)
        core.need(n > 0, "truncated display")
        view = view[n:]
    return buf


def handshake(conn):
    core.need(receive(conn, 12) == VERSION, "RFB version")
    conn.sendall(VERSION)
    core.need(receive(conn, 2) == b"\x01\x01", "unexpected RFB negotiation")
    conn.sendall(b"\x01")
    core.need(receive(conn, 4) == bytes(4), "RFB unavailable")
    conn.sendall(b"\x01")
    w, h, length = struct.unpack(">HH16xI", receive(conn, 24))
    core.need((w, h) == SIZE and 0 < length <= 512, "RFB geometry %dx%d" % (w, h))
    receive(conn, length)
    # SetPixelFormat, then SetEncodings with only encoding 0 (raw).
    conn.sendall(bytes(4) + PIXEL + struct.pack(">BBHi", 2, 0, 1, 0))


def discard(read, w, h):
    """Drain one live update. Never use its pixels for a capture."""
    kind, _, count = struct.unpack(">BBH", read(4))
    core.need(kind == 0 and 0 < count <= w*h//16, "invalid background update")
    pixels = 0
    for _ in range(count):
        x, y, width, height, encoding = struct.unpack(">HHHHi", read(12))
        pixels += width*height
        core.need(encoding == 0 and width > 0 and height > 0 and
                  x+width <= w and y+height <= h and pixels <= w*h, "bad damage")
        n = width*height*4
        core.need(len(read(n)) == n, "short damage")
    return pixels


def frame(read, w, h):
    kind, _, count = struct.unpack(">BBH", read(4))
    core.need(kind == 0 and 1 <= count <= h, "non-frame response")
    # A full-width request must return the complete screen, once, in
    # consecutive strips. No previously cached rectangle is ever reused.
    pix = bytearray()
    row = 0
    for _ in range(count):
        x, y, width, height, encoding = struct.unpack(">HHHHi", read(12))
        core.need(encoding == 0 and (x, y, width) == (0, row, w)
                  and 0 < height <= h-row, "unexpected display rectangle")
        pix.extend(read(width * height * 4))
        row += height
    core.need(row == h and len(pix) == w*h*4, "partial scanout")
    return pix


def ppm(pix, w, h):
    core.need(len(pix) == w*h*4, "wrong row stride")
    head = b"P6\n%d %d\n255\n" % (w, h)
    out = bytearray(len(head) + w*h*3)
    out[:len(head)] = head
    for channel in range(3):
        out[len(head)+channel::3] = pix[2-channel::4]
    return out


def controls():
    import io
    p = b"\x03\x02\x01\x00\x09\x08\x07\xff"
    head = struct.pack(">BBH", 0, 0, 2)
    def rect(row, x=0, w=2, h=1, encoding=0):
        return struct.pack(">HHHHi", x, row, w, h, encoding)+p
    first = head + rect(0)
    data = first + rect(1)
    rgb = b"\x01\x02\x03\x07\x08\x09"
    assert ppm(frame(io.BytesIO(data).read, 2, 2), 2, 2) == b"P6\n2 2\n255\n"+rgb*2
    bad = [b"\x02"+data[1:], bytes(4), data[:-1], first+rect(0),
           first+rect(2), first+rect(1,x=1), first+rect(1,w=1),
           first+rect(1,h=2), first+rect(1,h=0), first+rect(1,encoding=1)]
    for wire in bad:
        try:
            frame(io.BytesIO(wire).read, 2, 2)
        except (RuntimeError, struct.error):
            continue
        raise AssertionError("bad scanout accepted")
    valid = struct.pack(">BBH",0,0,1) + rect(1,x=4)
    assert discard(io.BytesIO(valid).read,16,2)==2
    for wire in (valid[:-1], first+rect(1,encoding=1), first+rect(2), first+rect(1,x=15)):
        try:
            discard(io.BytesIO(wire).read,16,2)
        except (RuntimeError,struct.error):
            continue
        raise AssertionError("bad damage accepted")
    print("READBACK_CONTROLS strips=2 damage=1 refused",len(bad)+4,flush=True)


@contextlib.contextmanager
def endpoint(run):
    root = core.ident(run, 0o700, True)
    path = run / "screen.sock"
    core.need(not os.path.lexists(path) and len(os.fsencode(path)) < 108, "display endpoint")
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as listener:
        listener.bind(str(path))
        st = path.lstat()
        core.need(stat.S_ISSOCK(st.st_mode) and st.st_uid == os.getuid()
                  and st.st_mode & 0o077 == 0 and st.st_nlink == 1, "socket mode")
        listener.settimeout(6)
        listener.listen(1)
        yield listener
        core.need(os.path.samestat(st, path.lstat()) and
                  core.ident(run, 0o700, True) == root, "display path changed")


class Reader:
    def __init__(self, listener, child):
        conn, _ = listener.accept()
        listener.close()
        try:
            peer = conn.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, struct.calcsize("3i"))
            core.need(struct.unpack("3i",peer) == (child.pid, os.getuid(), os.getgid())
                      and child.poll() is None and os.getuid() != 0, "display owner")
            conn.settimeout(1)
        except BaseException:
            conn.close()
            raise
        self.conn = conn
        self.worker = None
        self.failure = None
        self.pending = queue.Queue(4)
        self.done = queue.SimpleQueue()
        self.frames = []
        self.captured = self.background = self.longest = 0

    def start(self):
        handshake(self.conn)
        self.worker = threading.Thread(target=self.pull, name="display-reader",daemon=True)
        self.worker.start()
        print("READBACK mode=local-reverse-raw peer=child network=none input=none", flush=True)

    def pull(self):
        try:
            while True:
                try:
                    task = self.pending.get_nowait()
                except queue.Empty:
                    # A passive client makes the server back off its display
                    # refresh interval. Keep one incremental request pending.
                    # Only this worker can send a request and it always drains
                    # the entire reply before sending another one.
                    self.conn.sendall(struct.pack(">BBHHHH",3,1,0,0,*SIZE))
                    discard(lambda n: receive(self.conn,n), *SIZE)
                    self.background += 1
                    continue
                if task is None:
                    return
                target, seq, path, asked = task
                before = time.monotonic_ns()
                self.conn.sendall(UPDATE)
                pixels = frame(lambda n: receive(self.conn,n), *SIZE)
                end = time.monotonic_ns()
                self.longest = max(self.longest, end-asked)
                core.need(end-asked < 400_000_000, "display queue behind")
                core.put(path, ppm(pixels, *SIZE))
                self.done.put((target, seq, path, asked, before, end))
        except BaseException as exc:
            self.failure = exc

    def request(self, target, seq, path):
        self.pending.put_nowait((target, seq, path, time.monotonic_ns()))

    def drain(self, chat):
        if self.failure is not None:
            raise RuntimeError("display capture failed") from self.failure
        while not self.done.empty():
            target, seq, path, asked, before, end = self.done.get_nowait()
            core.ident(path)
            core.need(path.stat().st_size == 3072016, "unexpected dimensions")
            chat.picture(path.read_bytes(), seq)
            self.frames.append((target, seq, before, end))
            self.captured += 1
            if self.captured == 171:
                self.pending.put_nowait(None)

    def finish(self):
        self.worker.join(2)
        core.need(not self.worker.is_alive() and self.failure is None
                  and self.background > 0 and self.done.empty(), "display retirement")
        self.worker = None
        print("READBACK_LIVE discarded",self.background,"whole",self.captured,
              "max_request_ns",self.longest,flush=True)

    def close(self):
        try:
            if self.worker is not None:
                self.pending.put(None, timeout=2)
                self.worker.join(3)
                core.need(not self.worker.is_alive(), "display reader unfinished")
        finally:
            self.conn.close()
