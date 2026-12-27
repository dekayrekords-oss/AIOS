"""Select unchanged production disk loading and complete request generation."""
from pathlib import Path
import hashlib
import sys

def digest(text):
    return hashlib.sha256(text.encode()).hexdigest()

root = Path.cwd()
path = root / "revision-f/source/user/m2_llm_worker/src/main.rs"
assert path.resolve() == path and path.is_file()
source = path.read_text()
assert len(sys.argv) == 2 and digest(source) == sys.argv[1]

def block(signature):
    marker = "\n" + signature
    assert source.count(marker) == 1, signature
    i = source.index(marker) + 1
    return source[i:source.index("\n}", i) + 2]

selected = []
for name in ["MAX_SEQ", "TOKENS", "MODEL_FILE", "MODEL_FILE_BYTES", "FILE_CHUNK"]:
    lines = [x for x in source.splitlines() if x.startswith("const " + name + ":")]
    assert len(lines) == 1
    selected.extend(lines)
selected.extend(block(k) for k in ["struct Loaded<'a> {", "fn load_disk_model(", "fn generate("])
body = "\n\n".join(selected) + "\n"
assert body.count("forward(") == 2 and "load_disk_model(" in body
assert body.count("file_read(") == 2 and body.count("handle_close(") == 1
with (root / "selected_disk.rs").open("x") as out:
    out.write(body)
print("GENERATOR", digest(source), "BODY", digest(body), "BYTES", len(body.encode()))
