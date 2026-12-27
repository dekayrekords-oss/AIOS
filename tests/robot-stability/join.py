"""Join prior host fixtures without replacing any worker or control logic."""
from pathlib import Path
import hashlib

def read(file, digest):
    b = Path(file).read_bytes()
    assert hashlib.sha256(b).hexdigest() == digest, file
    return b.decode()

parallel = read("parallel.rs", "3c82b5f78eb53cb2b0a0362f5e76b3ea880b2fc046c2263a6d27d89f393a3cae")
drive = read("admit.rs", "72798301090adff6856bf574032e9ed511439a13c44ade7b6107c3c6ff65eb17")
consumer = read("joint.rs", "a268fe43d6317224d09cefb2f29550509ee5375327f457d5e7dad5c73f64acff")
pairs = [
    ("jobs,records,(rows,a_retry))=thread::scope", "jobs,records,(rows,a_retry),trace)=thread::scope"),
    ("        let controller=drive(", "        let extra=s.spawn(|| mixed::run(c,report,history,result));\n        let controller=drive("),
    ("recorder.join().unwrap(),controller)", "recorder.join().unwrap(),controller,extra.join().unwrap())"),
    ('    println!("CONCURRENT_OK");', '    println!("CONCURRENT_OK");\n    mixed::verify(&trace,&rows,&readings,&records);'),
]
orig = parallel
for a,b in pairs:
    assert parallel.count(a) == 1
    parallel = parallel.replace(a,b)
back = parallel
for a,b in reversed(pairs):
    assert back.count(b) == 1
    back = back.replace(b,a)
assert back == orig
# Remove the artificial counter and empty yield. The measured host clock
# and a once-per-specified-request pause are supplied by the new consumer.
atomic = "use std::sync::atomic::{AtomicU64, Ordering};\n"
assert drive.count(atomic) == 1
drive = drive.replace(atomic, "")
lo = drive.index("fn clock_ns()")
hi = drive.index('include!("selected_disk.rs");')
assert drive[lo:hi].count("fn ") == 2 and "fn yield_() {}" in drive[lo:hi]
drive = drive[:lo] + drive[hi:]
body = parallel + "\nmod mixed {\n" + drive + "\n" + consumer + "}\n"
with Path("measured.rs").open("x") as f:
    f.write(body)
print("JOINT_SOURCE", hashlib.sha256(body.encode()).hexdigest())
