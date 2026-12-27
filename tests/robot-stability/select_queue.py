"""Extract the production batch and admission code without a scheduler rewrite."""
from pathlib import Path
import hashlib
import sys
p=Path.cwd()/"revision-f/source/user/m2_llm_worker/src/main.rs"
assert p.is_file() and p.resolve()==p
w=p.read_text()
assert len(sys.argv)==2 and hashlib.sha256(w.encode()).hexdigest()==sys.argv[1]

def extract(left,right):
    assert w.count("\n"+left)==1 and w.count("\n"+right)==1
    i=w.index("\n"+left)+1
    j=w.index("\n}",w.index("\n"+right)+1)+2
    assert j>i
    return w[i:j]

def excerpt(src,start,stop):
    assert src.count(start)==src.count(stop)==1
    i=src.index(start)
    return src[i:src.index(stop,i)]

parts = []
for name in ("MAX_SEQ","TOKENS","PAR_MAX_TOKENS","PAR_PUBLISH_NS","PAR_IDLE_NS",
             "PAR_ARENA_FLOATS","PAR_SCRATCH_FLOATS","PAR_ROPE_FLOATS"):
    parts.append(next(line for line in w.splitlines() if line.startswith("const "+name+":")))
parts.append(extract("struct Loaded<'a> {","fn load_model("))
parts.append(extract("struct ParSeq<'a> {","fn step_par("))
par=extract("fn par(","fn par(")
init=excerpt(par,"    let mut model_buf = ","    let metric_map = ")
pump=excerpt(par,"    let mut served = ","    // Publish the counters")
assert pump.count("batch.step()")==pump.count("step_par(")==pump.count("admit_par(")==1
assert pump.count("read_par_request(")==1 and pump.count("cancel_all()")==1
# Avoid mapping guest handles. Capture the native counters directly.
parts.append("""fn drive(requests_sub: RingSubscriber, mut resp_pub: RingPublisher,
    requests:u64, idle_ms:u64, delta_tokens:usize, counters:&mut [u64;5]) -> isize {
"""+init+pump+"""
    *counters=[done,batch.max_active_seen() as u64,served,refused,batch.capacity() as u64];
    exit_code
}""")
data="\n\n".join(parts)+"\n"
with Path("native_queue.rs").open("x") as f:
    f.write(data)
print("QUEUE_BODY",sys.argv[1],hashlib.sha256(data.encode()).hexdigest())
