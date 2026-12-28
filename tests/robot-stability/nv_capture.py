"""Receive the virtual standard VGA's full scanouts on a private software peer."""
import contextlib
import os
import queue
import socket
import threading
import time

from gi.repository import Gio, GLib

import collections
import fcntl
import stat
import hashlib
from pathlib import Path
import select
import signal
import struct
import subprocess as sp
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
import runner as core

ROOT = "/org/qemu/Display1"
NAME = "org.qemu.Display1."
WIDTH, HEIGHT = 1280, 800
# pixman x8r8g8b8 and a8r8g8b8 are B,G,R,X in memory on little-endian x86.
FORMATS = (0x20020888, 0x20028888)


def validate(w, h, stride, fmt, n):
    core.need((w, h) == (WIDTH, HEIGHT) and stride == WIDTH * 4
              and fmt in FORMATS and n == stride * HEIGHT,
              "scanout shape %r" % ((w, h, stride, fmt, n),))


def ppm(raw, w, h):
    core.need(len(raw) == w*h*4, "incomplete color plane")
    prefix = b"P6\n%d %d\n255\n" % (w, h)
    pixels = bytearray(len(prefix) + w*h*3)
    pixels[:len(prefix)] = prefix
    for c in range(3):
        pixels[len(prefix)+c::3] = raw[2-c::4]
    return pixels


def initial_surface(spec, size, count, taken):
    # A newly opened listener can receive QEMU's unchanged initial surface.
    # Do not dequeue the request for this surface, or accept any of its bytes.
    if not taken and not count and spec == (640,480,2560,0x20020888) and size==1228800:
        return True
    validate(*spec, size)
    return False


def frame_times(row, bootstrap):
    # Sender and receiver share the host monotonic timebase. The child
    # may see a request before the parent returns from its send.
    core.need(len(row)==10 and all(type(n) is int and 0<=n<2**64 for n in row)
              and type(bootstrap) is int and bootstrap in (0,1), "capture clock shape")
    start, call, registered, ready, initial, entry, copied, detached, rgb, stored = row
    core.need(0<start<=call<registered<=ready<=entry<copied<=detached<=rgb<=stored
              and stored-start<400_000_000 and
              (ready<=initial<=entry if bootstrap else initial==0),
              "capture clock order or budget")


def frame_controls():
    good=[1,2,3,4,5,6,7,8,9,10]
    direct=[*good[:4],0,*good[5:]]
    frame_times(good,1)
    frame_times(direct,0)
    bad=[(good,0),(direct,1),(good,2),(good[:-1],1),([*good[:-1],400_000_001],1),
         ([*good[:-1],2**64],1),([*good[:-1],True],1)]
    for i in range(10):
        x=good.copy()
        x[i]=0 if i!=9 else 7
        bad.append((x,1))
    for row,flag in bad:
        try:
            frame_times(row,flag)
        except RuntimeError:
            continue
        raise AssertionError("bad capture sample")
    print("FRAME_CONTROLS valid=2 refused=%d"%len(bad),flush=True)


def controls():
    frame_controls()
    fmt = FORMATS[0]
    n = WIDTH * HEIGHT * 4
    validate(WIDTH, HEIGHT, 5120, fmt, n)
    assert ppm(bytes([3,2,1,255, 6,5,4,0]), 2, 1) == b"P6\n2 1\n255\n\1\2\3\4\5\6"
    for case in [(WIDTH,HEIGHT,5120,fmt,n-1), (WIDTH,HEIGHT,5119,fmt,n),
                 (WIDTH,HEIGHT,5120,0,n), (WIDTH,HEIGHT-1,5120,fmt,n-5120)]:
        try:
            validate(*case)
        except RuntimeError:
            continue
        raise AssertionError("bad scanout passed")
    boot = (640,480,2560,0x20020888)
    assert initial_surface(boot,1228800,0,0)
    assert not initial_surface((WIDTH,HEIGHT,5120,fmt),n,1,0)
    for case in [(boot,1228800,1,0),(boot,1228800,0,1),(boot,1228799,0,0),
                 ((640,480,2560,0),1228800,0,0),((640,480,2559,fmt),1228800,0,0)]:
        try:
            initial_surface(*case)
        except RuntimeError:
            continue
        raise AssertionError("bad initial surface passed")
    print("SCANOUT_TEST full=1 refused=4", flush=True)
    print("SURFACE_TEST initial_skipped=1 desktop=1 refused=5", flush=True)


def interface():
    methods = {"Scanout": ("u",)*4 + ("ay",), "Update": ("i",)*4 + ("u","u","ay"),
               "MouseSet": ("i",)*3, "CursorDefine": ("i",)*4 + ("ay",), "Disable": ()}
    xml = '<node><interface name="org.qemu.Display1.Listener">'
    for name, fields in methods.items():
        xml += '<method name="%s">' % name
        for field in fields:
            xml += '<arg type="%s" direction="in"/>' % field
        xml += '</method>'
    xml += '<property name="Interfaces" type="as" access="read"/></interface></node>'
    return Gio.DBusNodeInfo.new_for_xml(xml)


def open_peer(endpoint, delayed=False):
    core.need(endpoint.family == socket.AF_UNIX and endpoint.getpeername() == "",
              "anonymous local peer required")
    sock = Gio.Socket.new_from_fd(os.dup(endpoint.fileno()))
    stream = sock.connection_factory_create_connection()
    flags = Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT
    if delayed:
        flags |= Gio.DBusConnectionFlags.DELAY_MESSAGE_PROCESSING
    client = Gio.DBusConnection.new_sync(stream, None, flags, None, None)
    client.set_exit_on_close(False)
    return client


class Feed:
    def __init__(self, channel):
        self.channel = channel
        self.started = threading.Event()
        self.wanted = threading.Event()
        self.stopping = threading.Event()
        self.detached = threading.Event()
        self.received = False
        self.bootstrap = 0
        self.initial_ns = 0
        self.pending = queue.Queue(4)
        self.completed = queue.SimpleQueue()
        self.thread = None
        self.failure = None
        self.frames = []
        self.full = self.damage = self.captured = 0
        self.context = GLib.MainContext.new()
        self.loop = GLib.MainLoop.new(self.context, False)

    def check(self):
        if self.failure:
            raise RuntimeError("display peer stopped") from self.failure

    def start(self):
        self.thread = threading.Thread(target=self.receive, name="scanout", daemon=True)
        self.thread.start()
        core.need(self.started.wait(6), "scanout registration timeout")
        self.check()
        print("SCANOUT_PEER local=1 gl=off input=none", flush=True)

    def request(self, key):
        self.check()
        core.need(self.started.is_set() and self.thread.is_alive() and
                  not self.wanted.is_set() and not self.stopping.is_set() and
                  self.full == self.damage == self.captured == 0, "display request state")
        self.pending.put_nowait(key)
        self.wanted.set()

    def receive(self):
        self.context.push_thread_default()
        try:
            with contextlib.ExitStack() as stack:
                console = open_peer(self.channel)
                stack.callback(console.close_sync, None)
                core.need(console.get_capabilities() & Gio.DBusCapabilityFlags.UNIX_FD_PASSING,
                          "display descriptor passing")
                # Parsing our static interface requires no display request.
                node = interface()
                # Keep the private transport authenticated, but do not stream
                # the whole desktop during boot or the first four seconds.
                # Only the guest exposure marker authorizes our one listener.
                self.started.set()
                core.need(self.wanted.wait(212), "display request deadline")
                if self.stopping.is_set():
                    return
                core.need(self.pending.qsize() == 1, "expected one pending frame")
                first, second = socket.socketpair(socket.AF_UNIX)
                with first, second:
                    fds = Gio.UnixFDList.new()
                    index = fds.append(second.fileno())
                    self.call_ns = time.monotonic_ns()
                    console.call_with_unix_fd_list_sync(
                        None, ROOT+"/Console_0", NAME+"Console", "RegisterListener",
                        GLib.Variant("(h)", (index,)), GLib.VariantType.new("()"),
                        Gio.DBusCallFlags.NONE, 3000, fds, None)
                    self.registered_ns = time.monotonic_ns()
                    del fds
                    listener = open_peer(first, True)
                stack.callback(listener.close_sync, None)
                key = listener.register_object(
                    ROOT+"/Listener", node.interfaces[0], self.handle,
                    lambda *args: GLib.Variant("as", []), None)
                core.need(key > 0, "register software screen")
                stack.callback(listener.unregister_object, key)
                self.ready_ns = time.monotonic_ns()
                listener.start_message_processing()
                if not self.stopping.is_set():
                    self.loop.run()
                if self.received:
                    listener.flush_sync(None)
        except BaseException as exc:
            self.failure = exc
        finally:
            self.started.set()
            self.context.pop_thread_default()
            self.detached.set()

    def handle(self, conn, sender, path, iface, method, args, request):
        try:
            if method == "Scanout":
                entered = time.monotonic_ns()
                spec = tuple(args.get_child_value(i).get_uint32() for i in range(4))
                size = args.get_child_value(4).get_size()
                if initial_surface(spec,size,self.bootstrap,self.full):
                    core.need(self.wanted.is_set() and self.pending.qsize()==1, "unrequested initial surface")
                    self.bootstrap = 1
                    self.initial_ns = entered
                    request.return_value(GLib.Variant("()", ()))
                    return
                self.full += 1
                try:
                    key = self.pending.get_nowait()
                except queue.Empty:
                    key = None
                if key is not None:
                    data = args.get_child_value(4)
                    validate(*spec, data.get_size())
                    raw = data.get_data_as_bytes().get_data()
                    core.need(len(raw) == WIDTH*HEIGHT*4, "short color buffer")
                    end = time.monotonic_ns()
                    core.need(0 < end-key[3] < 400_000_000, "scanout deadline")
                    core.need(not self.received and self.full == 1, "extra full frame")
                    self.received = True
                    self.completed.put((key, entered, end, raw))
            elif method == "Update":
                # A patch never substitutes for a requested complete image.
                self.damage += 1
            elif method == "Disable":
                core.need(not self.frames and self.pending.empty(), "display unavailable")
            else:
                core.need(method in ("MouseSet", "CursorDefine"), "unknown display method")
            request.return_value(GLib.Variant("()", ()))
            if self.received:
                self.loop.quit()
        except BaseException as exc:
            self.failure = exc
            request.return_dbus_error(NAME+"Invalid", "invalid screen")
            self.loop.quit()

    def close(self):
        if self.thread:
            self.stopping.set()
            self.wanted.set()
            # Also wake a loop still crossing its entry check on abort.
            source = GLib.idle_source_new()
            source.set_callback(lambda *_: (self.loop.quit(), False)[1])
            source.attach(self.context)
            self.loop.quit()
            self.thread.join(3)
            core.need(not self.thread.is_alive(), "scanout reader did not stop")
            self.thread = None

    def finish(self):
        self.check()
        core.need(self.detached.is_set() and self.received and self.wanted.is_set(),
                  "display listener still attached")
        core.need(len(self.frames) == self.captured == self.full == 1
                  and self.pending.empty() and self.completed.empty(), "scanout count")
        core.need(all(t <= s for t, s, _, _ in self.frames) and
                  all(a[1] < b[0] and a[3] < b[3] for a, b in zip(self.frames, self.frames[1:])),
                  "scanout sequence")
        ns = sorted(z-a for t,s,a,z in self.frames)
        print("SCREEN_IO count",len(ns),"median_ns",ns[0],"p95_ns",ns[0],
              "max_ns",ns[-1],"over_period",sum(d>=4_000_000 for d in ns),flush=True)
        print("SCANOUT_BOOT discarded", self.bootstrap, "detached", self.detached.is_set(), flush=True)
        print("SCANOUT_COUNTS whole", self.full, "partial", self.damage,
              "captured", self.captured, flush=True)

# Only numeric frame jobs and receipts flow over this private, ordered link.
# The display process never gets a descriptor for QMP, model, disks or ROS.
JOB = struct.Struct("<IIQ")
DONE = struct.Struct("<II10Q32s")


FRAME = 16 + WIDTH * HEIGHT * 3
SHAPE = fcntl.F_SEAL_GROW | fcntl.F_SEAL_SHRINK
FROZEN = SHAPE | fcntl.F_SEAL_WRITE | fcntl.F_SEAL_SEAL


def bank(fd, access, seals):
    st = os.fstat(fd)
    core.need(stat.S_ISREG(st.st_mode) and st.st_nlink == 0 and st.st_uid == os.getuid()
              and stat.S_IMODE(st.st_mode) == 0o600 and st.st_size == 1 * FRAME
              and fcntl.fcntl(fd, fcntl.F_GETFL) & os.O_ACCMODE == access
              and fcntl.fcntl(fd, fcntl.F_GET_SEALS) == seals, "frame bank")
    return st


def serve(peer, link, writer):
    bank(writer, os.O_WRONLY, SHAPE)
    base = Path.cwd()
    identity = core.ident(base, 0o700, True)
    link.settimeout(8)
    if link.recv(32) != b"connect":
        return
    feed = Feed(peer)
    last = 0
    deadline = time.monotonic()+212
    try:
        feed.start()
        link.sendall(b"ready")
        while time.monotonic() < deadline:
            feed.check()
            if select.select([link], [], [], .003 if last != feed.captured else .1)[0]:
                msg = link.recv(64)
                if not msg or msg == b"abort":
                    return
                if msg == b"finish":
                    feed.finish()
                    core.need(identity == core.ident(base, 0o700, True), "output directory")
                    link.sendall(b"closed")
                    return
                target, seq, ask = JOB.unpack(msg)
                core.need(24 <= target <= seq < 2118 and last < 1 and
                          0 <= time.monotonic_ns()-ask < 400_000_000, "late display request")
                path = base / ("sim%04d.ppm" % target)
                feed.request((target, seq, path, ask))
                last += 1
            while True:
                try:
                    (t, s, path, begin), entered, end, raw = feed.completed.get_nowait()
                except queue.Empty:
                    break
                core.need(feed.detached.wait(.3), "display disconnect deadline")
                feed.check()
                detached = time.monotonic_ns()
                image = ppm(raw, WIDTH, HEIGHT)
                rgb = time.monotonic_ns()
                core.need(identity == core.ident(base, 0o700, True), "capture owner")
                core.need(len(image) == FRAME and feed.captured < 1 and
                          os.pwrite(writer, image, FRAME * feed.captured) == FRAME, "frame write")
                stamp = time.monotonic_ns()
                core.need(begin < end <= stamp < begin+400_000_000, "image storage deadline")
                if stamp-begin >= 80_000_000:
                    print("SCREEN_DELAY target",t,"request",begin,"received",end,"stored",stamp,flush=True)
                times = (begin, feed.call_ns, feed.registered_ns, feed.ready_ns,
                         feed.initial_ns, entered, end, detached, rgb, stamp)
                frame_times(times, feed.bootstrap)
                link.sendall(DONE.pack(t,s,*times,hashlib.sha256(image).digest()))
                feed.frames.append((t,s,begin,end))
                feed.captured += 1
        raise RuntimeError("display lifetime")
    finally:
        feed.close()


class Reader:
    def __init__(self, link, proc, root, mem):
        self.mem, self.receipts = mem, []
        self.times = None
        self.link, self.proc, self.root = link, proc, root
        self.captured = 0
        self.queue = collections.deque()
        self.done = False

    def start(self):
        self.link.settimeout(7)
        self.link.sendall(b"connect")
        core.need(self.link.recv(100)==b"ready", "display startup")
        self.link.setblocking(False)

    def request(self, target, seq, path):
        core.need(len(self.queue)<4 and path==self.root/("sim%04d.ppm" % target),
                  "frame backlog")
        key = target,seq,time.monotonic_ns()
        self.link.sendall(JOB.pack(*key))
        self.queue.append((key,path))

    def drain(self, chat):
        core.need(self.proc.poll() is None, "scanout reader failed")
        while select.select([self.link], [], [], 0)[0]:
            reply = self.link.recv(128)
            core.need(len(reply)==DONE.size and self.queue, "frame receipt")
            t,s,*times,digest = DONE.unpack(reply)
            frame_times(times, int(times[4]!=0))
            begin,end = times[0],times[6]
            core.need(self.times is None and times[-1]<=time.monotonic_ns(),
                      "duplicate or future frame times")
            self.times = tuple(times)
            key,path = self.queue.popleft()
            core.need((t,s,begin)==key and begin<end<=time.monotonic_ns()<begin+400_000_000,
                      "display order or timeout")
            image = os.pread(self.mem, FRAME, self.captured*FRAME)
            core.need(len(image)==FRAME and hashlib.sha256(image).digest()==digest, "image bytes")
            self.receipts.append((path,digest))
            chat.picture(image,s)
            self.captured += 1
        if self.queue:
            core.need(time.monotonic_ns()-self.queue[0][0][2] < 400_000_000, "display behind")

    def finish(self):
        core.need(self.captured == 1 and not self.queue, "whole scanout count")
        self.link.settimeout(4)
        self.link.sendall(b"finish")
        core.need(self.link.recv(128)==b"closed", "display retirement")
        core.need(self.proc.wait(timeout=4)==0, "display exit")
        fcntl.fcntl(self.mem, fcntl.F_ADD_SEALS, FROZEN)
        bank(self.mem, os.O_RDWR, FROZEN)
        self.done = True

    def save(self):
        core.need(self.done and len(self.receipts)==1, "frame bank incomplete")
        bank(self.mem, os.O_RDWR, FROZEN)
        for i,(p,digest) in enumerate(self.receipts):
            image = os.pread(self.mem, FRAME, i*FRAME)
            core.need(len(image)==FRAME and hashlib.sha256(image).digest()==digest, "saved bytes")
            core.put(p, image)
        print("SCREEN_STORED sealed=1 rechecked=1", flush=True)


@contextlib.contextmanager
def reader(run, env, channel):
    parent, worker = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
    with parent, worker, contextlib.ExitStack() as stack:
        mem = os.memfd_create("planes", os.MFD_ALLOW_SEALING | os.MFD_CLOEXEC)
        stack.callback(os.close, mem)
        os.fchmod(mem, 0o600)
        os.posix_fallocate(mem,0,1*FRAME)
        fcntl.fcntl(mem, fcntl.F_ADD_SEALS, SHAPE)
        out = os.open("/proc/self/fd/%d" % mem, os.O_WRONLY | os.O_CLOEXEC)
        stack.callback(os.close, out)
        core.need(os.path.samestat(bank(mem, os.O_RDWR, SHAPE), bank(out, os.O_WRONLY, SHAPE)),
                  "frame descriptor mapping")
        fds = (channel.fileno(), worker.fileno(), out)
        core.need(min(fds)>2 and fds[0]!=fds[1] and os.getuid()!=0, "screen descriptors")
        child = sp.Popen([sys.executable,"-I","-B","-u",str(Path(__file__).resolve()),
                          "--scanout", *map(str,fds)], cwd=run, env=env,
                         pass_fds=fds, stdin=sp.DEVNULL, close_fds=True, start_new_session=True)
        obj = Reader(parent, child, run, mem)
        handle = None
        try:
            handle = os.pidfd_open(child.pid)
            core.need(os.path.samefile("/proc/%d/exe"%child.pid, sys.executable), "screen executable")
            worker.close()
            channel.close()
            yield obj
        finally:
            worker.close()
            if child.poll() is None:
                parent.settimeout(.2)
                with contextlib.suppress(OSError):
                    parent.sendall(b"abort")
            try:
                rc = child.wait(timeout=5)
            except sp.TimeoutExpired:
                core.need(handle is not None,"missing display pidfd")
                signal.pidfd_send_signal(handle,signal.SIGKILL)
                rc = child.wait(timeout=3)
            finally:
                if handle is not None:
                    os.close(handle)
            print("SCREEN_REAP status",rc,"complete",int(obj.done),flush=True)
            if sys.exc_info()[0] is None:
                core.need(rc == 0 and obj.done, "scanout worker was not successful")


if __name__ == "__main__":
    core.need(sys.flags.isolated and sys.dont_write_bytecode and __debug__ and os.getuid()!=0
              and len(sys.argv)==5 and sys.argv[1]=="--scanout", "private reader only")
    os.umask(0o077)
    with socket.socket(fileno=int(sys.argv[2])) as peer, socket.socket(fileno=int(sys.argv[3])) as link:
        core.need(peer.family==link.family==socket.AF_UNIX and peer.getpeername()==link.getpeername()==""
                  and peer.type==socket.SOCK_STREAM and link.type==socket.SOCK_SEQPACKET, "peers")
        serve(peer,link,int(sys.argv[4]))
