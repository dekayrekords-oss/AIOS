"""Additional normalizations, new-turn and ACK behavior for the route change."""
import contextlib
import hashlib
import importlib.util
import os
from pathlib import Path
import tempfile
import threading

assert __debug__
base = Path.cwd()
source = base / "stability/recovery_b.py"
assert source.resolve() == source
assert hashlib.sha256(source.read_bytes()).hexdigest() == "74bf719247e3395d5f2f721446b015f11031effa3ad50ff16c8fdf16df75f923"
spec = importlib.util.spec_from_file_location("fixture", source)
fx = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fx)
assert fx.chat.sp.Popen is fx.forbid and fx.chat.socket.socket is fx.forbid
sim = fx.Simulation()
def connected(directory, stack):
    with (directory / "vision.bin").open("xb") as stream:
        stream.write(fx.camera())
    common = dict(SIMULATION=sim if profile != "absent" else None, eyes=vars(fx.eyes), check_model=lambda: None,
                  PRELOAD_LOCAL_MODEL=False)
    link = fx.chat.Bridge(common, directory, stack, audit=False)
    g = fx.Guest(link)
    link.thread.start()
    stack.callback(link.close)
    g.send(b"firmware\n\n" + fx.chat.HELLO + b"\n")
    g.sync()
    assert link.handshakes == 1
    return link, g


profile = os.environ["PROFILE"]
assert profile in ("fresh", "quiet", "absent")
sim.mode = "quiet" if profile == "quiet" else "normal"

seen = set()
def expect(q, expected):
    assert q not in seen
    seen.add(q)
    got = fx.chat._observation_route(q, vars(fx.eyes))
    assert got == expected, (q, got, expected)

visual = (True, False, None)
motion = (False, True, None)
general = (False, False, None)
for leader in ("", "Please ", "Could you ", "Can you tell me "):
    for end in ("?", " right now.", " currently!"):
        for subject in ("the slide", "the robot", "our cart", "my arm", "it"):
            for pattern in ("how fast is {} moving", "is {} moving left or right",
                            "which way is {} going", "where is {}", "is {} moving"):
                expect((leader + pattern.format(subject) + end).upper(), motion)
            for pattern in ("what is {} seeing", "what is in front of {}",
                            "is there anything in front of {}", "what can {} detect"):
                expect(leader + pattern.format(subject) + end, visual)
        for pattern in ("what is a robot camera", "what is an image", "how does a camera work",
                        "what is a vision sensor", "how does a robot see", "what is machine vision",
                        "what does an image detector do", "what is a camera lens"):
            expect(leader + pattern + end, general)
assert len(seen) == 636
for leader in ("tell me ", "can you tell me ", "please let me know "):
    for actor in ("the robot", "the slide", "my cart", "our arm", "it"):
        for question in ("how fast {} is going", "which way {} is moving", "where {} is",
                         "whether {} is stopped", "if {} is moving"):
            expect(leader + question.format(actor), motion)
        for question in ("what {} is seeing", "what {} can see", "what {} recognizes"):
            expect(leader + question.format(actor), visual)
assert len(seen) == 756
print("INDIRECT 120")
for q in ("camera","look around","what's ahead","show the live camera",
          "what do you see", "what is blocking the robot", "why is the robot stopped"):
    assert fx.chat._observation_route(q, vars(fx.eyes)) == visual, q
for q in ("which way is the robot moving","robot status","robot position",
          "where is the cart","what direction is it moving","robot direction"):
    assert fx.chat._observation_route(q, vars(fx.eyes)) == motion, q
for q in ("What is a camera?", "What is a CPU?", "Explain the difference between a camera and a sensor."):
    assert fx.chat._observation_route("robot status and " + q, vars(fx.eyes)) == (False, True, q)
for q in ("what is the camera seeing", "camera", "check my slide speed", "robot status and arithmetic"):
    try:
        fx.chat._observation_route("robot status and " + q, vars(fx.eyes))
    except fx.chat.Failed as error:
        assert "separately" in str(error)
    else:
        raise AssertionError(q)

assert profile == "fresh"
with contextlib.ExitStack() as stack:
    d = Path(tempfile.mkdtemp(prefix="additional-", dir=os.environ["CARGO_TARGET_DIR"]))
    link, guest = connected(d, stack)
    for kind, question in (("image","What is the robot seeing?"), ("status","How fast is the slide moving?")):
        for reset in (True, False):
            for finish in (b"\x1a", b"\x15"):
                guest.ordinary("seed history")
                history = list(link.model.history)
                messages = guest.exchange(question, reset=reset, finish=finish)
                assert len(messages) == 1 and messages[0][0] == "P1"
                assert link.model.history == ([] if reset else history)
                assert not link.model.staged and set(link.model.jobs) in (set(), {"boot"}, {"sensor_boot"})
                guest.ordinary("What is a camera?")
            sim.mode = "old" if kind == "image" else "quiet"
            history = list(link.model.history)
            before = len(fx.plan.prompts)
            messages = guest.exchange(question, reset=reset)
            assert len(messages)==1 and messages[0][0]=="E1" and "fresh" in messages[0][1].lower()
            assert link.model.history == ([] if reset else history) and len(fx.plan.prompts)==before
            sim.mode = "normal"
            assert guest.exchange(question)[-1][0]=="R1"
    assert not link.error
assert not link.thread.is_alive() and not link.model.jobs and not link.model.child
assert all(ep.closed and ep.proc.poll() is not None for ep in fx.plan.endpoints)
print("EXTRA normalized=636 legacy=13 compound=7 previews_declined=8 expiry=4 restored=4 alive=0")
