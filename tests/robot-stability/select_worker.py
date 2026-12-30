"""Use the production live worker from the model setup to its final result."""
from pathlib import Path
import hashlib

def sha(data):
    return hashlib.sha256(data.encode()).hexdigest()

root = Path.cwd()
path = root / "revision-f/source/user/m2_llm_worker/src/main.rs"
assert path.resolve() == path and path.is_file()
w = path.read_text()
assert sha(w) == "ea5061249c699533babb748b0507e3e472d1d1a6af0b988a20cc56e99440e4b7"

def block(signature):
    assert w.count("\n" + signature)==1, signature
    at = w.index("\n" + signature) + 1
    return w[at:w.index("\n}", at) + 2]

selected = []
for symbol in ("MAX_SEQ", "TOKENS", "KV_METRIC_WORDS"):
    declarations = [v for v in w.splitlines() if v.startswith("const " + symbol + ":")]
    assert len(declarations) == 1
    selected += declarations
for signature in ("struct Loaded<'a> {", "fn load_context_model(", "fn refuse_too_long("):
    selected.append(block(signature))
live = block("fn live(")
body = live[live.index("    let mut model_buf = "):]
assert body.count("for turn in 0..2 {")==1
assert body.count("kv.zone_reset(Zone::Ephemeral);")==1
assert body.count("forward_zone(")==2 and body.count("forward(")==2
assert body.count("deltas.read(")==1
assert body.count("unsafe {") == 1 and "from_raw_parts_mut(metric_map.base()" in body
prefix = """fn native_turns(now: Snapshot, requests_sub: &mut Pipe, deltas: &mut Pipe,
    mut resp_pub: RingPublisher<'_>, metrics: &mut [u64; KV_METRIC_WORDS]) -> isize {
    let discovery = 4u64;
    let metric_h = metrics.as_mut_ptr();
"""
selected.append(prefix + body)
name = root / "selected_worker.rs"
with name.open("x") as f:
    f.write("\n\n".join(selected) + "\n")
assert name.read_text().endswith(body + "\n")
print("WORKER",sha(w),"BODY",sha(body),"BYTES",len(body.encode()))
