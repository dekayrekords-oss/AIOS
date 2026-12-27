"""Use production reads and model code with controllable SDK delivery metadata."""
from pathlib import Path
import hashlib
import sys

base = Path.cwd()
src = base / "revision-f/source/user/m2_llm_worker/src/main.rs"
assert src.resolve() == src and src.is_file()
w = src.read_text()
assert len(sys.argv)==2 and hashlib.sha256(w.encode()).hexdigest()==sys.argv[1]

def cut(data, start, end):
    assert data.count(start)==1, start
    i=data.index(start)
    return data[i:data.index(end,i)]

def fn(name):
    return cut(w,"\nfn "+name+"(","\n}")+"\n}"

live = fn("live")
normal = fn("run")
batch = fn("par")
assert cut(live,"    let mut model_buf = ","\n}") in Path("selected_worker.rs").read_text()
pin = cut(live,"    let pinned_token = {","\n    if forward_zone(")
req = cut(normal,"        let mut req_raw = [","\n        let Some(req) = req else")
delta = "    let mut delta_raw = [0u8; ContextDelta::BYTES];"
count = cut(normal,delta,"\n    let mut now_raw")
parcount = cut(batch,delta,"\n    let req_cfg")
parts = [
    "fn pin_for(cfg: &ModelConfig, now: Snapshot) -> usize {\n    let vocab = cfg.vocab_size as u64;\n"+pin+"\n    pinned_token\n}",
    "fn ordinary(requests_sub: &mut Pipe) -> Option<LlmRequest> {\n    let deadline = clock_ns()+2_000_000_000;\n"+req+"\n    req\n}",
    "fn ordinary_count(deltas: &mut Pipe) -> usize {\n"+count+"\n    delta_tokens\n}",
    "fn batch_count(deltas: &mut Pipe) -> usize {\n"+parcount+"\n    delta_tokens\n}",
    fn("read_par_request"),
]
old=Path("turns.rs").read_text()
# Only replace the memory source and let the publisher copy short samples.
i=old.index("struct Snapshot;")
j=old.index("struct Pipe(",i)
shim=old[:i]+old[j:]
assert shim.count("raw.copy_from_slice(&v);")==1
shim=shim.replace("raw.copy_from_slice(&v);","raw[..v.len()].copy_from_slice(&v);")
assert shim[shim.index("#[test]"):]==old[old.index("#[test]"):]
for file,code in (("arrival.rs","\n\n".join(parts)+"\n"),("fresh_turns.rs",shim)):
    with (base/file).open("x") as f:
        f.write(code)
    print("SAMPLE_SOURCE",file,hashlib.sha256(code.encode()).hexdigest())
