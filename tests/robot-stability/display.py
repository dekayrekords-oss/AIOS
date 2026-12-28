"""Receive the virtual standard VGA's full scanouts on a private software peer."""
import contextlib
import os
import queue
import socket
import threading
import time

from gi.repository import Gio, GLib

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


def controls():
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
    print("SCANOUT_TEST full=1 refused=4", flush=True)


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


class Reader:
    def __init__(self, channel):
        self.channel = channel
        self.started = threading.Event()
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

    def receive(self):
        self.context.push_thread_default()
        try:
            with contextlib.ExitStack() as stack:
                console = open_peer(self.channel)
                stack.callback(console.close_sync, None)
                core.need(console.get_capabilities() & Gio.DBusCapabilityFlags.UNIX_FD_PASSING,
                          "display descriptor passing")
                first, second = socket.socketpair(socket.AF_UNIX)
                with first, second:
                    fds = Gio.UnixFDList.new()
                    index = fds.append(second.fileno())
                    console.call_with_unix_fd_list_sync(
                        None, ROOT+"/Console_0", NAME+"Console", "RegisterListener",
                        GLib.Variant("(h)", (index,)), GLib.VariantType.new("()"),
                        Gio.DBusCallFlags.NONE, 3000, fds, None)
                    del fds
                    listener = open_peer(first, True)
                stack.callback(listener.close_sync, None)
                node = interface()
                key = listener.register_object(
                    ROOT+"/Listener", node.interfaces[0], self.handle,
                    lambda *args: GLib.Variant("as", []), None)
                core.need(key > 0, "register software screen")
                stack.callback(listener.unregister_object, key)
                listener.start_message_processing()
                self.started.set()
                self.loop.run()
        except BaseException as exc:
            self.failure = exc
        finally:
            self.started.set()
            self.context.pop_thread_default()

    def handle(self, conn, sender, path, iface, method, args, request):
        try:
            if method == "Scanout":
                self.full += 1
                try:
                    key = self.pending.get_nowait()
                except queue.Empty:
                    key = None
                if key is not None:
                    spec = tuple(args.get_child_value(i).get_uint32() for i in range(4))
                    data = args.get_child_value(4)
                    validate(*spec, data.get_size())
                    raw = data.get_data_as_bytes().get_data()
                    core.need(len(raw) == WIDTH*HEIGHT*4, "short color buffer")
                    end = time.monotonic_ns()
                    core.need(0 < end-key[3] < 400_000_000, "scanout deadline")
                    self.completed.put((key, end, raw))
            elif method == "Update":
                # A patch never substitutes for a requested complete image.
                self.damage += 1
            elif method == "Disable":
                core.need(not self.frames and self.pending.empty(), "display unavailable")
            else:
                core.need(method in ("MouseSet", "CursorDefine"), "unknown display method")
            request.return_value(GLib.Variant("()", ()))
        except BaseException as exc:
            self.failure = exc
            request.return_dbus_error(NAME+"Invalid", "invalid screen")
            self.loop.quit()

    def close(self):
        if self.thread:
            self.loop.quit()
            self.thread.join(3)
            core.need(not self.thread.is_alive(), "scanout reader did not stop")
            self.thread = None

    def request(self, target, seq, path):
        self.check()
        self.pending.put_nowait((target, seq, path, time.monotonic_ns()))

    def drain(self, chat):
        self.check()
        while True:
            try:
                (t, s, p, begin), end, raw = self.completed.get_nowait()
            except queue.Empty:
                return
            # Never write a reconstructed or cached region in place of a frame.
            image = ppm(raw, WIDTH, HEIGHT)
            chat.picture(image, s)
            core.put(p, image)
            self.frames.append((t, s, begin, end))
            self.captured += 1

    def finish(self):
        self.check()
        core.need(len(self.frames) == self.captured == 171 and self.full >= 171
                  and self.pending.empty() and self.completed.empty(), "scanout count")
        core.need(all(t <= s for t, s, _, _ in self.frames) and
                  all(a[1] < b[0] and a[3] < b[3] for a, b in zip(self.frames, self.frames[1:])),
                  "scanout sequence")
        ns = sorted(z-a for t,s,a,z in self.frames)
        print("SCREEN_IO count",len(ns),"median_ns",ns[85],"p95_ns",ns[162],
              "max_ns",ns[-1],"over_period",sum(d>=4_000_000 for d in ns),flush=True)
        print("SCANOUT_COUNTS whole", self.full, "partial", self.damage,
              "captured", self.captured, flush=True)
