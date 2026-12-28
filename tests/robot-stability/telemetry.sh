#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1
case "$1" in
    wire-checked) flags=(-C overflow-checks=on -C debuginfo=0) ;;
    wire-optimized) flags=(-O) ;;
    *) exit 2 ;;
esac
cd "$GITHUB_WORKSPACE"
echo "7dbe5ba167c91a0e825e5b4247a27100a18b1ed4223878f854e9904c5574b500  tests/robot-stability/run.sh" | sha256sum --check
# Reuse the original exact 752-input assembly and the before/after guard.
source <(sed -n '1,51p' tests/robot-stability/run.sh)
echo "a0dd8c931a9bde8e9a6e3733b406f55365e29d618a1f05ef5e6d4bc195999b81  telemetry.rs" | sha256sum --check
export AFFINITY_SOURCE="$out/affinity.rs"
python3 -I -B - <<'PY'
import os, hashlib
from pathlib import Path
src=Path("revision-f/source/kernel/src/desktop/onboard.rs").read_text()
assert src.count("fn affinity_fault(")==1
assert src.count("if affinity_fault(t.cpu_mask, 2 << i, self.masks_seen, id.captured, now)")==1
assert "if now >= self.limits[1]" in src and "start < self.limits[1]" in src
assert "clock().checked_add(3000 * MS)" in src
a=src.index("fn affinity_fault(")
b=src.index("\n}",a)+2
code=src[a:b]
with Path(os.environ["AFFINITY_SOURCE"]).open("x") as f:
    f.write(code)
print("WIRE_SOURCE",hashlib.sha256(code.encode()).hexdigest())
PY
rustc --edition=2021 --test -Dwarnings "${flags[@]}" telemetry.rs -o "$out/wire"
"$out/wire" --nocapture --test-threads=1 | tee "$out/wire.log"
grep -Fq "WIRE_AFFINITY checks=6048" "$out/wire.log"
grep -Eq 'test result: ok. [1-9][0-9]+ passed; 0 failed; 0 ignored; 0 measured; 0 filtered out' "$out/wire.log"
grep -Fq 'split_telemetry_orders_marks_at_packet_edges_with_four_fifos_only ... ok' "$out/wire.log"
check_inputs
echo "752 inputs verified after $1"
