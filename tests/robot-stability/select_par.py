"""Use exact production sequence and sample bodies with a memory publisher."""
from pathlib import Path
import hashlib
import sys

root = Path.cwd()
path = root / "revision-f/source/user/m2_llm_worker/src/main.rs"
assert path.resolve() == path and path.is_file()
src = path.read_text()
assert len(sys.argv) == 2 and hashlib.sha256(src.encode()).hexdigest() == sys.argv[1]

def through(first, last):
    assert src.count("\n"+first) == src.count("\n"+last) == 1, (first, last)
    i = src.index("\n"+first)+1
    return src[i:src.index("\n}", src.index("\n"+last)+1)+2]

parts = []
for name in ("MAX_SEQ","TOKENS","PAR_MAX_TOKENS","PAR_PUBLISH_NS"):
    parts.append(next(x for x in src.splitlines() if x.startswith("const "+name+":")))
parts += [through("struct Loaded<'a> {", "fn load_model("),
          through("struct ParSeq<'a> {", "fn refuse_par_too_long("),
          through("fn admit_par(", "fn sample_par(")]
data = "\n\n".join(parts)+"\n"
for sig in ("fn load_model(", "fn sample_par(", "fn finish_par(", "fn admit_par(",
            "fn publish_par(", "fn reply_par_error(", "fn cancel(", "fn carve_kv<'a>("):
    assert data.count(sig)==1, sig
with (root/"sample_body.rs").open("x") as out:
    out.write(data)
print("SELECTOR_SOURCE",sys.argv[1],"batch_body",hashlib.sha256(data.encode()).hexdigest())
