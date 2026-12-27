"""Drive real bridge FIFOs across failed first questions. All text is synthetic."""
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
cases = [
    ("old-camera", "old", "camera", b"\x04"),
    ("no-camera", "quiet", "what do you see?", b"\x04"),
    ("no-speed", "quiet", "robot speed", b"\x04"),
    ("split-query", "quiet", "robot status and what is a cache?", b"\x04"),
    ("preview-cancel", "normal", "camera", b"\x1a"),
    ("preview-refusal", "normal", "what do you see?", b"\x15"),
]
bad = []
total = 0


def connected(directory, stack):
    with (directory / "vision.bin").open("xb") as stream:
        stream.write(fx.camera())
    common = dict(SIMULATION=sim, eyes=vars(fx.eyes), check_model=lambda: None,
                  PRELOAD_LOCAL_MODEL=False)
    link = fx.chat.Bridge(common, directory, stack, audit=False)
    g = fx.Guest(link)
    link.thread.start()
    stack.callback(link.close)
    g.send(b"firmware\n\n" + fx.chat.HELLO + b"\n")
    g.sync()
    assert link.handshakes == 1
    return link, g


with contextlib.ExitStack() as stack:
    directory = Path(tempfile.mkdtemp(prefix="boundary-", dir=os.environ["CARGO_TARGET_DIR"]))
    link, guest = connected(directory, stack)
    model = link.model
    for reset in (False, True):
        for name, mode, q, ack in cases:
            total += 1
            guest.send(b"\x18")
            guest.sync()
            assert not model.history and not model._facts and not model.staged
            marker = "SYNTHETIC-ITEM-" + str(total)
            # Give the old conversation both a compact sensor fact and ordinary text.
            seen = guest.exchange("which way is the robot moving?")
            assert seen[-1][0] == "R1" and len(model._facts) == 1
            guest.ordinary(marker)
            assert marker in model.prompt_context()[0].decode()
            assert len(model.history) == 2 and len(model._facts) == 1
            prior = list(model.history)
            old_facts = list(model._facts)
            # No reset on invalid checksum or repeated sequence.
            guest.send(fx.chat.frame("N1", guest.seq, "unused"))
            guest.send(fx.chat.frame("N1", guest.seq+1, "fake").replace(b"fake", b"bad!"))
            guest.sync()
            assert model.history == prior and model._facts == old_facts
            sim.mode = mode
            before = len(fx.plan.prompts)
            seen = guest.exchange(q, reset=reset, finish=ack)
            assert len(seen) == 1 and seen[0][0] == ("E1" if ack == b"\x04" else "P1")
            if ack == b"\x04":
                assert "fresh" in seen[0][1].lower()
            else:
                assert link.events[-1] == dict(kind="CANCEL", delivered=False)
            assert before == len(fx.plan.prompts) and not model.staged
            old_text = marker in model.prompt_context()[0].decode()
            old_fact = bool(model._facts)
            live_previous = any(ep.proc.poll() is None for ep in fx.plan.endpoints)
            preserved = model.history == prior and model._facts == old_facts
            cleared = not model.history and not model._facts and not live_previous
            sim.mode = "normal"
            guest.ordinary("explain addition")
            channel, actual = fx.plan.prompts[-1]
            assert channel == 0 and "explain addition" in actual
            leaked = marker in actual
            assert all(set(v) == {"kind", "delivered"} for v in link.events)
            ok = (cleared and not old_text and not old_fact and not leaked) if reset else (
                preserved and old_text and old_fact and leaked)
            kind = "N1" if reset else "Q1"
            print(f"BOUNDARY {kind} case={name} history={int(old_text)} "
                  f"fact={int(old_fact)} next={int(leaked)} ok={int(ok)}", flush=True)
            if not ok:
                bad.append((kind, name))
    assert link.bad == 2*total and link.orphan_controls == 0
    assert not link.error and not model.staged
assert not link.thread.is_alive()
assert all(ep.closed and ep.proc.poll() is not None for ep in fx.plan.endpoints)
assert not any(t.name.startswith(("aios-", "local-model-")) for t in threading.enumerate())
assert not model.jobs and not model.history and not model._facts and not model.child
assert total == 12
print(f"BOUNDARY_END checks={total} violations={len(bad)} invalid_controls={link.bad} alive=0", flush=True)
assert not bad, bad
