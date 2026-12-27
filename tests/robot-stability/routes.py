"""Separate robot observations from ordinary questions over real FIFOs. All text is synthetic."""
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
table = {
    "camera": [
        "camera", "What do you see?", "What is the robot seeing?",
        "What's in front of the robot?", "What's ahead?", "Show the live camera.",
        "What's blocking the slide?", "What does the camera see right now?",
        "Can you see anything in the way?", "Is there anything on the belt?",
        "What is the camera looking at?", "What is on the conveyor?",
        "Why did the slide stop?", "Can you tell me what you see?",
        "Is the lane clear?", "Is anything in front of you?", "What can the robot see?",
        "Do you see anything?", "What is the slide seeing?", "Check the camera feed",
        "What objects are in view?", "Is there an obstacle ahead?", "Describe this frame",
        "Please show me the current camera image", "What can you see right now?",
    ],
    "motion": [
        "Robot status", "robot speed", "robot position", "where is the robot?",
        "How fast is the slide moving?", "Is the slide moving left or right?",
        "Which way is the slide moving?", "What is the robot's speed?",
        "How fast is the robot going?", "Is it moving?", "Is the robot moving?",
        "Where is the slide?", "Where's the cart?", "What is the slide position?",
        "What's the current robot position?", "What direction is the robot moving?",
        "Tell me how fast the slide is moving.", "Which way is it going?",
        "Show me the robot status", "What's the current speed of the slide?",
        "Is the cart stopped?", "Please give me the robot's current position.",
        "How fast are we moving?", "Can you check the slide speed?",
    ],
    "general": [
        "What is a camera?", "What is an object?", "What is a belt?",
        "What is vision?", "What is an image?", "What is a scene?",
        "What is a view?", "What is a robot?", "What is an obstacle?",
        "What is a camera frame?", "What is computer vision?", "What is an object in Rust?",
        "What is a slide?", "How does a robot see?", "Do robots see in color?",
        "What does a camera do?", "How does a camera work?", "What is a robot camera?",
        "What is the speed of light?", "Explain how motion sensors work.",
        "Explain the word stop.", "What is a conveyor belt?", "What does an object detector do?",
        "Show me how to parse an image.", "What is machine vision?", "What is a CPU?",
        "How do I see a list of files?", "What is an image sensor?", "Define velocity.",
        "How does a camera see in the dark?", "What does the word camera mean?",
        "Can robots move?", "What is 17 plus 9?", "What is the difference between a slide and a rail?",
        "What is camera resolution?", "What does seeing mean?", "Where is Paris?",
    ],
    "two": [
        "Robot status and what do you see?", "robot status and robot speed",
        "Robot status and what is in front of you?", "Robot status and camera",
        "Robot status and which way is the robot moving?",
        "Robot status and robot status and what is 5+6?",
    ],
    "joint": [
        "robot status and what is a cache?", "Robot status and what is a camera?",
        "Robot status and explain CPU cores.",
    ],
}
assert len(set().union(*table.values())) == sum(map(len, table.values()))
failures = []
checks = 0
with contextlib.ExitStack() as stack:
    d = Path(tempfile.mkdtemp(prefix="routing-", dir=os.environ["CARGO_TARGET_DIR"]))
    link, guest = connected(d, stack)
    model = link.model
    for intent, questions in table.items():
        for number, question in enumerate(questions, 1):
            first = number % 2 == 1
            if first:
                guest.ordinary("seed a new conversation")
            prior = list(model.history)
            before = len(fx.plan.prompts)
            calls = sim.calls
            turns = guest.exchange(question, reset=first)
            assert not link.error and not model.staged
            k, text = turns[-1]
            sent = fx.plan.prompts[before:]
            if intent == "two" or (intent != "general" and profile != "fresh"):
                ok = (k == "E1" and len(turns) == 1 and not sent and
                      model.history == ([] if first else prior) and
                      any(word in text.lower() for word in ["separat", "fresh", "no simulation"]))
            elif intent == "general":
                ok = (k == "R1" and text == "A private stable reply arrived successfully."
                      and len(sent) == 1 and sent[0][0] == 0 and question in sent[0][1]
                      and sim.calls == calls and model.history[-1] == (question, text))
            elif intent == "camera":
                ok = (k == "R1" and len(sent) == 1 and "Frame 50: Rubber duck." in text
                      and "Qwen read HOLD" in text and sent[0][1].startswith(fx.eyes.SEED.decode()))
            elif intent == "motion":
                ok = (k == "R1" and len(sent) == 1 and sent[0][0] == 1
                      and "left at 24 mm/s" in text and "Qwen confirmed" in text)
            else:
                suffix = question[len("robot status and "):]
                ok = (k == "R1" and len(sent) == 2 and {ch for ch, _ in sent} == {0, 1}
                      and "left at 24 mm/s" in text and "Qwen confirmed" in text
                      and " Answer: A private stable reply arrived successfully." in text
                      and model.history[-1] == (suffix, "A private stable reply arrived successfully."))
            checks += 1
            if not ok:
                failures.append(f"{intent}-{number}")
                print("MISMATCH", intent, number, k, "model_calls", len(sent), flush=True)
    assert all(set(e) == {"kind", "delivered"} for e in link.events)
    assert link.bad == 0 and link.orphan_controls == 0 and len(link.events) <= 48
assert not link.thread.is_alive()
assert all(ep.closed and ep.proc.poll() is not None for ep in fx.plan.endpoints)
assert not any(t.name.startswith(("aios-", "local-model-")) for t in threading.enumerate())
assert not model.jobs and not model.history and not model._facts and not model.child
print(f"ROUTES profile={profile} checks={checks} wrong={len(failures)} alive=0", flush=True)
assert checks == sum(map(len, table.values()))
assert not failures, failures
