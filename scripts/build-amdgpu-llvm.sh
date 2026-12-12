#!/usr/bin/env bash
# Build an AMDGPU-only LLVM (llc + ld.lld) for the GPU-8 kernel pipeline.
#
# Fetches pinned sources by sha256, builds ONLY what compiling RDNA2 code
# objects needs (the AMDGPU target + LLD), and installs the result into a
# directory of the caller's choosing. Never installs, never touches the system
# toolchain, needs no GPU, no ROCm and no root.
#
# Usage: scripts/build-amdgpu-llvm.sh [out-dir]
#   out-dir   where the toolchain is installed (default: $TMPDIR/aios-amdgpu-llvm)
# Env:        JOBS (default: $(sysctl -n hw.ncpu) on macOS, nproc on Linux)
#             WORK (scratch build dir, default: <out-dir>.build)
#
# The tool is not vendored into this repo: this script is how it is rebuilt.
# The pinned sha256s are what this repo's fixtures
# (tools/amdgpu-kernels/matmul.hsaco) were compiled and linked with.

set -euo pipefail

LLVM_VERSION=23.1.7
LLVM_SHA256=dad1251bcc0b96000c6dc68097b571b7de9794cb77c30c0adbd35d297de6923c
LLVM_BASE="https://github.com/llvm/llvm-project/releases/download/llvmorg-${LLVM_VERSION}"
LLVM_TARBALL="llvm-project-${LLVM_VERSION}.src.tar.xz"

CMAKE_VERSION=3.31.6
CMAKE_SHA256=330b9514f5112e5ed4fb08b8b05803b776fd9b539a6ae12927d14dcc0ee2ba8d
CMAKE_TARBALL="cmake-${CMAKE_VERSION}-macos-universal.tar.gz"

NINJA_VERSION=1.12.1
NINJA_SHA256=89a287444b5b3e98f88a945afa50ce937b8ffd1dcc59c555ad9b1baf855298c9
NINJA_ZIP="ninja-mac.zip"

HERE="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$HERE/.." && pwd)"

OUT_DIR="${1:-${TMPDIR:-/tmp}/aios-amdgpu-llvm}"
WORK="${WORK:-${OUT_DIR%/}.build}"
mkdir -p "$OUT_DIR" "$WORK"

JOBS="${JOBS:-}"
if [ -z "$JOBS" ]; then
  if command -v sysctl >/dev/null 2>&1; then JOBS="$(sysctl -n hw.ncpu)";
  else JOBS="$(nproc)"; fi
fi

die() { echo "build-amdgpu-llvm: $*" >&2; exit 1; }

# fetch URL FILE EXPECTED_SHA256 — download to WORK/FILE and verify the digest.
fetch() {
  local url="$1" file="$2" want="$3"
  if [ -f "$file" ]; then
    local got
    got="$(shasum -a 256 "$file" | awk '{print $1}')"
    if [ "$got" = "$want" ]; then echo "using cached $file"; return 0; fi
    echo "cached $file has sha256 $got, want $want; re-fetching" >&2
    rm -f "$file"
  fi
  echo "fetching $url"
  curl -sSfL --retry 3 -o "$file.part" "$url" || die "fetch failed: $url"
  mv "$file.part" "$file"
  local got
  got="$(shasum -a 256 "$file" | awk '{print $1}')"
  [ "$got" = "$want" ] || die "sha256 mismatch for $file: got $got want $want"
}

# Build tools: use the host's when present, else the pinned scratch copies.
CMAKE_BIN="$(command -v cmake || true)"
NINJA_BIN="$(command -v ninja || true)"
if [ -z "$CMAKE_BIN" ]; then
  fetch "https://github.com/Kitware/CMake/releases/download/v${CMAKE_VERSION}/${CMAKE_TARBALL}" \
        "$WORK/$CMAKE_TARBALL" "$CMAKE_SHA256"
  rm -rf "$WORK/cmake"; mkdir -p "$WORK/cmake"
  tar -xzf "$WORK/$CMAKE_TARBALL" -C "$WORK/cmake" --strip-components=1
  CMAKE_BIN="$WORK/cmake/CMake.app/Contents/bin/cmake"
fi
if [ -z "$NINJA_BIN" ]; then
  fetch "https://github.com/ninja-build/ninja/releases/download/v${NINJA_VERSION}/${NINJA_ZIP}" \
        "$WORK/$NINJA_ZIP" "$NINJA_SHA256"
  command -v unzip >/dev/null 2>&1 || die "unzip is required to extract ninja"
  rm -rf "$WORK/ninja"; mkdir -p "$WORK/ninja"
  unzip -q -o "$WORK/$NINJA_ZIP" -d "$WORK/ninja"
  NINJA_BIN="$WORK/ninja/ninja"
fi
command -v "$CMAKE_BIN" >/dev/null 2>&1 || die "cmake not usable: $CMAKE_BIN"
[ -x "$NINJA_BIN" ] || die "ninja not executable: $NINJA_BIN"
# cmake finds "Ninja" on PATH; when we fetched our own, put it there for this run.
export PATH="$(cd "$(dirname "$NINJA_BIN")" && pwd):$PATH"

# LLVM source, pinned and verified.
fetch "$LLVM_BASE/$LLVM_TARBALL" "$WORK/$LLVM_TARBALL" "$LLVM_SHA256"
SRC="$WORK/llvm-src"
if [ ! -f "$SRC/llvm/CMakeLists.txt" ]; then
  rm -rf "$SRC"; mkdir -p "$SRC"
  tar -xf "$WORK/$LLVM_TARBALL" -C "$SRC" --strip-components=1
fi

# Configure: AMDGPU target only, LLD for the code-object link, nothing else.
BUILD="$WORK/llvm-build"
if [ ! -f "$BUILD/build.ninja" ]; then
  "$CMAKE_BIN" -G Ninja -S "$SRC/llvm" -B "$BUILD" \
    -DCMAKE_BUILD_TYPE=Release \
    -DLLVM_ENABLE_PROJECTS=lld \
    -DLLVM_TARGETS_TO_BUILD=AMDGPU \
    -DLLVM_INCLUDE_TESTS=OFF \
    -DLLVM_INCLUDE_EXAMPLES=OFF \
    -DLLVM_INCLUDE_BENCHMARKS=OFF \
    -DLLVM_ENABLE_BINDINGS=OFF \
    -DLLVM_ENABLE_LIBXML2=OFF \
    -DLLVM_ENABLE_ZSTD=OFF \
    -DLLVM_ENABLE_ASSERTIONS=OFF \
    -DLLVM_OPTIMIZED_TABLEGEN=ON
fi

# Build the two tools, then install just those two files.
"$NINJA_BIN" -C "$BUILD" -j "$JOBS" llc lld
mkdir -p "$OUT_DIR/bin"
for tool in llc ld.lld; do
  [ -x "$BUILD/bin/$tool" ] || die "expected $tool in $BUILD/bin"
  install -m 0755 "$BUILD/bin/$tool" "$OUT_DIR/bin/$tool"
done

echo "build-amdgpu-llvm: installed llc and ld.lld to $OUT_DIR/bin"
echo "tool version as built:"
"$OUT_DIR/bin/llc" --version | head -2
"$OUT_DIR/bin/ld.lld" --version
echo "rebuild the fixtures with (from $REPO_ROOT/tools/amdgpu-kernels):"
echo '  llc    -mtriple=amdgcn-amd-amdhsa -mcpu=gfx1036 -filetype=obj matmul.ll -o matmul.o'
echo '  ld.lld -shared matmul.o -o matmul.hsaco'