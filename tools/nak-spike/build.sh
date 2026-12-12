#!/bin/bash
# NAK build proof - card NAK-build (follow-up to docs/research/NAK_SPIKE.md).
#
# Extracts Mesa's NAK shader compiler at the pinned revision, builds it as a
# host tool with no meson/ninja/bindgen installs (cargo + Apple clang only),
# and compiles the GPU-10 exit-test-shaped matmul compute kernel for SM 8.6
# (GA102 / RTX 3090) to SASS, printing the sizes this repo's spike asked for.
#
# Usage: tools/nak-spike/build.sh [mesa-revision]
# Env:   WORK (scratch dir, default $TMPDIR/aios-nak-repro), MAKO=uv|python
#        (how to run the mako-based Mesa generators; default: uv with a
#        throwaway mako, else expect a system python3 with mako importable)
#
# No system installs: cargo fetches its crates, and the mako dependency is
# satisfied by `uv run --with mako` (user-local cache) unless MAKO=python.

set -euo pipefail

REV="${1:-a667be68f11224477d19aebaabc96ea2bc9e2fcf}"
HERE="$(cd "$(dirname "$0")" && pwd)"
CRATES="$HERE/crates"
WORK="${WORK:-${TMPDIR:-/tmp}/aios-nak-repro}"
MESA="$WORK/mesa"
GEN="$WORK/gen"
OUT="$WORK/out"
MAKO_MODE="${MAKO:-uv}"

# mako-based generators: Mesa's code generators import mako, which this Mac's
# system python3 lacks. uv provides it from its user-local cache with no
# system install; MAKO=python uses a system python3 that already has mako.
mako_py() {
   if [ "$MAKO_MODE" = "python" ]; then
      python3 "$@"
   else
      uv run --with mako python3 "$@"
   fi
}

mkdir -p "$OUT"

# ---------------------------------------------------------------- 1. Mesa pin
if [ ! -d "$MESA/.git" ]; then
   git init -q "$MESA"
   git -C "$MESA" remote add origin https://gitlab.freedesktop.org/mesa/mesa.git
fi
git -C "$MESA" fetch -q --depth 1 --filter=blob:none origin "$REV"
git -C "$MESA" checkout -q FETCH_HEAD

# ------------------------------------------------- 2. one in-tree source patch
# nak.h wraps struct nak_shader_info in
#     #pragma GCC diagnostic push
#     #pragma GCC diagnostic error "-Wpadded"
# which Apple clang honours above any command-line flag (the struct has real
# padding in its unions, so bindgen and the C compile both fail). The pragma
# is diagnostics-only and changes no layout; drop exactly those three lines.
# (Doing this with sed is how the first attempt also lost uint32_t hdr[32];
# this python touches nothing else and asserts the field survives.)
python3 - "$MESA/src/nouveau/compiler/nak.h" <<'EOF'
import sys
p = sys.argv[1]
lines = open(p).read().split("\n")
out, removed = [], 0
for l in lines:
   if l.strip() == "#pragma GCC diagnostic push":
      removed += 1; continue
   if l.strip() == '#pragma GCC diagnostic error "-Wpadded"':
      removed += 1; continue
   if l.strip() == "#pragma GCC diagnostic pop":
      removed += 1; continue
   out.append(l)
assert removed == 3, f"expected 3 literal pragma lines, removed {removed}"
src = "\n".join(out)
assert "uint32_t hdr[32];" in src, "hdr[32] must survive"
open(p, "w").write(src)
EOF

# ------------------------------------------------------------- 3. generators
# 3a. NIR core (mako) into the tree so existing includes resolve unchanged.
NIR="$MESA/src/compiler/nir"; mkdir -p "$GEN/nir"
# nir_opcodes_*_py, nir_builder_opcodes_h.py and nir_constant_expressions.py
# print to stdout; the intrinsic generators and nir_opt_algebraic.py take --out.
mako_py "$NIR/nir_opcodes_h.py"          > "$GEN/nir/nir_opcodes.h"
mako_py "$NIR/nir_opcodes_c.py"          > "$GEN/nir/nir_opcodes.c"
mako_py "$NIR/nir_builder_opcodes_h.py"  > "$GEN/nir/nir_builder_opcodes.h"
mako_py "$NIR/nir_constant_expressions.py" > "$GEN/nir/nir_constant_expressions.c"
mako_py "$NIR/nir_intrinsics_h.py" --out "$GEN/nir/nir_intrinsics.h"
mako_py "$NIR/nir_intrinsics_indices_h.py" --out "$GEN/nir/nir_intrinsics_indices.h"
mako_py "$NIR/nir_intrinsics_c.py" --out "$GEN/nir/nir_intrinsic.c"
mako_py "$NIR/nir_opt_algebraic.py" --out "$GEN/nir/nir_opt_algebraic.c"
cp "$GEN/nir/"*.h "$GEN/nir/"*.c "$NIR/"

# 3b. NAK's own algebraic lowering over that tree (mako).
mako_py "$MESA/src/nouveau/compiler/nak_nir_algebraic.py" \
   -p "$NIR" --out "$GEN/nir/nak_nir_algebraic.c"
cp "$GEN/nir/nak_nir_algebraic.c" "$MESA/src/nouveau/compiler/"

# 3c. util/format (plain python3; needs the yaml as a positional argument).
FMT="$MESA/src/util/format"
python3 "$FMT/u_format_table.py" --enums "$FMT/u_format.yaml" > "$FMT/u_format_gen.h"
python3 "$FMT/u_format_table.py" --header "$FMT/u_format.yaml" > "$FMT/u_format_pack.h"
python3 "$FMT/u_format_table.py" "$FMT/u_format.yaml" > "$FMT/u_format_table.c"

# 3d. glsl builtin types (mako).
mako_py "$MESA/src/compiler/builtin_types_h.py" "$MESA/src/compiler/builtin_types.h"
mako_py "$MESA/src/compiler/builtin_types_c.py" "$MESA/src/compiler/builtin_types.c"

# 3e. nvidia_headers Rust crate (plain python3; mirrors the 65-class loop in
#     src/nouveau/headers/meson.build, skipping clc8b0 whose class header is
#     absent at this pin and unused by NAK).
NHDR="$MESA/src/nouveau/headers"; GNH="$GEN/nvidia_headers"; mkdir -p "$GNH"
CLASSES="cl85b5 cl902d cl9039 cl906f cl9097 cl90b5 cl90c0 cl91c0 cl9297 cla040 cla0b5 cla06f cla097 cla140 cla16f cla1c0 cla197 cla26f cla297 clb06f clb097 clb0b5 clb0c0 clb197 clb1c0 clc06f clc097 clc197 clc1b5 clc1c0 cla0c0 clc0b5 clc0c0 clc36f clc397 clc3b5 clc3c0 clc46f clc56f clc597 clc5b0 clc5b5 clc5c0 clc697 clc6b5 clc6c0 clc797 clc7b0 clc7b5 clc7c0 clc86f clc96f clc997 clc9b0 clc9b5 clc9c0 clca6f clcab5 clcb97 clcbc0 clcd97 clcdc0 clcec0 clce97"
PREV=""
for cl in $CLASSES; do
   if [ -n "$PREV" ] && [ "${PREV: -2}" = "${cl: -2}" ]; then
      mako_py "$NHDR/class_parser.py" --in-h "$NHDR/nvidia/classes/$cl.h" \
         --prev-in-h "$NHDR/nvidia/classes/$PREV.h" --out-rs "$GNH/nvh_classes_$cl.rs"
   else
      mako_py "$NHDR/class_parser.py" --in-h "$NHDR/nvidia/classes/$cl.h" \
         --out-rs "$GNH/nvh_classes_$cl.rs"
   fi
   PREV="$cl"
done
for f in $(ls "$NHDR/nvidia/classes/" | grep -E "c0qmd\.h$" | sed 's/qmd.h//'); do
   mako_py "$NHDR/struct_parser.py" --in-h "$NHDR/nvidia/classes/${f}qmd.h" \
      --out-rs "$GNH/nvh_classes_${f}_qmd.rs"
done
for f in $(ls "$NHDR/nvidia/classes/" | grep -E "sph\.h$" | sed 's/sph.h//'); do
   mako_py "$NHDR/struct_parser.py" --in-h "$NHDR/nvidia/classes/${f}sph.h" \
      --out-rs "$GNH/nvh_classes_${f}_sph.rs"
done
mako_py "$NHDR/lib_rs_gen.py" --out-rs "$GNH/lib.rs" $(ls "$GNH"/*.rs | grep -v "/lib.rs")
cp "$GNH"/*.rs "$CRATES/nvidia-headers/src/"

# 3f. NAK instruction-latency tables (only sm100 is data-generated at this pin;
#     the sm20..sm120 tables ship as checked-in nak/*_instr_latencies.rs).
mako_py "$MESA/src/nouveau/compiler/latencies/lat_rs_gen.py" \
   -p "$NHDR" --out-rs "$GEN/latencies_sm100.rs" --sm sm100 \
   "$MESA/src/nouveau/compiler/latencies/sm100/"*.csv
mako_py "$MESA/src/nouveau/compiler/latencies/lib_rs_gen.py" \
   -p "$NHDR" --out-rs "$GEN/latencies_lib.rs" sm100
cp "$GEN/latencies_sm100.rs" "$CRATES/nak-latencies/src/sm100.rs"
cp "$GEN/latencies_lib.rs"  "$CRATES/nak-latencies/src/lib.rs"

# ------------------------------------------------------- 4. build the tool
# bindgen needs libclang; the Xcode/CLT copy ships with macOS.
export LIBCLANG_PATH="${LIBCLANG_PATH:-/Library/Developer/CommandLineTools/usr/lib}"
export MESA_SRC="$MESA"
cd "$CRATES/.."
cargo build -q --release -p nakspike
cp target/release/nakspike "$OUT/nakspike"

# ------------------------------------------------------------- 5. run it
cd "$OUT"
./nakspike | tee "$OUT/nak-build-proof.txt"