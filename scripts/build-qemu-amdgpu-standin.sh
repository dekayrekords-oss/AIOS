#!/usr/bin/env bash
# Build the AIOS QEMU stand-ins: QEMU 11.1.4 + the amd-gfx-standin (GPU-7) and
# nv-gsp-standin (GPU-9) devices, in one binary.
#
# The script keeps its GPU-7 name so the step-6 docs stay valid; it now applies
# the one combined patch (tools/qemu-standin/qemu-standin.patch) that carries
# both devices.
#
# Same shape as scripts/build-amdgpu-llvm.sh: pinned sources by sha256, a
# scratch build dir, nothing installed system-wide, no root. Works on both
# hosts the gates run on:
#   - macOS arm64  (this Mac): glib/pixman do not exist here, so the pinned
#     prebuilt conda-forge osx-arm64 packages are used.
#   - Linux x86-64 (meow): the host's glib/pixman through pkg-config are used
#     when present; otherwise the same pinned prebuilt conda-forge linux-64
#     packages are (meow has neither).
#
# Usage: scripts/build-qemu-amdgpu-standin.sh [out-dir]
#   out-dir   install dir (default $TMPDIR/aios-qemu-standin)
# Env:        JOBS (default: the host's CPU count)
#            WORK (scratch build dir, default <out-dir>.build)
#            DEPS=host   force the host's glib/pixman even if pkg-config says
#                         they are missing (fails loudly if they really are)
#            DEPS=pins   force the pinned prebuilts even when the host has them
#
# The device sources live in tools/amdgpu-standin/ and tools/nv-gsp-standin/;
# their QEMU build wiring is the one combined patch in tools/qemu-standin/,
# applied here. Both devices are GPL-2.0-only, like QEMU itself, and are never
# linked into AIOS.

set -euo pipefail

QEMU_VERSION=11.1.4
QEMU_SHA256=2ec793f6eb71425797906837e05f7539df2ba580810d5bcfcbb06f2dc9b07458
QEMU_URL="https://download.qemu.org/qemu-${QEMU_VERSION}.tar.xz"

# glib and pixman: no real prebuilt package exists for them on conda-forge in
# this world (both are hollow metapackages), and the Mac has neither linked, so
# the reproducible path is to build them from pinned sources into the same
# scratch prefix. God approved this fallback on 2026-12-05.
GLIB_VERSION=2.90.2
GLIB_SHA256=edf473b4f5ee70a31d2410622ee605dc4a2c8c46dbc0ec53c9abbaf3960232fd
GLIB_URL="https://download.gnome.org/sources/glib/2.90/glib-${GLIB_VERSION}.tar.xz"
PIXMAN_VERSION=0.46.4
PIXMAN_SHA256=d09c44ebc3bd5bee7021c79f922fe8fb2fb57f7320f55e97ff9914d2346a591c
PIXMAN_URL="https://www.cairographics.org/releases/pixman-${PIXMAN_VERSION}.tar.gz"

NINJA_VERSION=1.12.1
case "$(uname -s)" in
    Darwin)
        NINJA_FILE="ninja-mac.zip"
        NINJA_SHA256=89a287444b5b3e98f88a945afa50ce937b8ffd1dcc59c555ad9b1baf855298c9
        ;;
    Linux)
        NINJA_FILE="ninja-linux.zip"
        NINJA_SHA256=6f98805688d19672bd699fbbfa2c2cf0fc054ac3df1f0e6a47664d963d530255
        ;;
    *)
        echo "build-qemu-standin: unsupported host $(uname -s)" >&2
        exit 1
        ;;
esac
NINJA_URL="https://github.com/ninja-build/ninja/releases/download/v${NINJA_VERSION}"

case "$(uname -s)-$(uname -m)" in
    Darwin-arm64) CONDA_SUBDIR=osx-arm64 ;;
    Linux-x86_64) CONDA_SUBDIR=linux-64 ;;
    *)
        echo "build-qemu-standin: no pinned deps for $(uname -s)-$(uname -m)" >&2
        exit 1
        ;;
esac
CONDA_BASES="https://conda.anaconda.org/conda-forge/${CONDA_SUBDIR}
https://mirrors.tuna.tsinghua.edu.cn/anaconda/cloud/conda-forge/${CONDA_SUBDIR}
https://mirror.nju.edu.cn/anaconda/cloud/conda-forge/${CONDA_SUBDIR}"
# path relative to the conda-forge root, sha256, in build order.
case "$CONDA_SUBDIR" in
    osx-arm64)
        CONDA_PINS="pixman-0.46.4-h784d473_3.conda 4779cd57231ce2e96fac643fcbdd4a6f51a57986264545445574e9c4acf526d3
libpkgconf-3.0.11-h602ebc4_1.conda 46fc29277884a7032dd0a5e04c0ddda90b5a27e9bff4df24b0c9fdd629046789
pkgconf-3.0.11-pkg_config_h06e840c_1.conda c0bf01ae09cc8bd24c230049797b66cd286eec7c3b600c1c7b4ddb01bd051237
libffi-3.7.0-h47dc5ef_1.conda 2783389a7b9dda04c62cc54c6bbeb03dd3cef24b3fc642715d02a3fa19464a9a
zlib-1.3.2-hd9a3630_4.conda b52770095a722ff034d06faa941acbc96a2f9041ceeaa24a75e13d1298fe9e89"
        ;;
    linux-64)
        CONDA_PINS="pixman-0.46.4-h54a6638_3.conda 829d8288764282de5a9f7b9169acb75cc7dc0b6c3fe2535cfe87dea3436bbc5d
libpkgconf-3.0.11-hebe6cf0_1.conda 948d0e57ff5ec47ad7dbc118d08d68158d62fb75df140d351eba7d28b982803d
pkgconf-3.0.11-h95173a0_1.conda d8d34c3640d47f8aba17ac5afaf73b8ca2342dfba0f10daad5f1dd8a0300e3e6
libffi-3.7.0-h81df57d_1.conda c8c7583ef063bc3c430f1d48298e5ad24f796a35c22ed5b14183325825a61106
zlib-1.3.2-hc0fcb76_4.conda 82cc3327a428ecee3b615b9df2e9ec3574738f2972e7ce27e1852a948bd7adae"
        ;;
esac

HERE="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$HERE/.." && pwd)"
PATCH="$REPO_ROOT/tools/qemu-standin/qemu-standin.patch"

OUT_DIR="${1:-${TMPDIR:-/tmp}/aios-qemu-standin}"
WORK="${WORK:-${OUT_DIR%/}.build}"
mkdir -p "$OUT_DIR" "$WORK"

JOBS="${JOBS:-}"
if [ -z "$JOBS" ]; then
    if command -v sysctl >/dev/null 2>&1; then JOBS="$(sysctl -n hw.ncpu)";
    elif command -v nproc >/dev/null 2>&1; then JOBS="$(nproc)";
    else JOBS=4; fi
fi

die() { echo "build-qemu-standin: $*" >&2; exit 1; }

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

# A python3 new enough for QEMU 11's build (macOS ships 3.9 in /usr/bin; the
# newer one is usually in a prefix bin dir).
PYTHON=""
for candidate in python3.13 python3.12 python3.11 python3.10 python3; do
    if command -v "$candidate" >/dev/null 2>&1; then
        version="$("$candidate" -c 'import sys; print("%d.%d" % sys.version_info[:2])')"
        if [ "$(printf '%s\n' "3.10" "$version" | sort -V | head -1)" = "3.10" ]; then
            PYTHON="$candidate"
            break
        fi
        [ -z "$PYTHON" ] && PYTHON="$candidate"
    fi
done
[ -n "$PYTHON" ] || die "python3 is required (meson runs on it)"
command -v git >/dev/null 2>&1 || die "git is required to seed and patch the tree"

# --- ninja (pinned prebuilt) and meson (from the QEMU tarball's own wheel).
if ! command -v ninja >/dev/null 2>&1; then
    NINJA_BIN="$WORK/ninja/ninja"
    if [ ! -x "$NINJA_BIN" ]; then
        fetch "$NINJA_URL/$NINJA_FILE" "$WORK/$NINJA_FILE" "$NINJA_SHA256"
        command -v unzip >/dev/null 2>&1 || die "unzip is required to extract ninja"
        rm -rf "$WORK/ninja"; mkdir -p "$WORK/ninja"
        unzip -q -o "$WORK/$NINJA_FILE" -d "$WORK/ninja"
    fi
    export PATH="$(cd "$WORK/ninja" && pwd):$PATH"
fi

# The QEMU tarball ships a meson wheel (python/wheels/meson-*.whl); install it
# into a private venv so glib and pixman can be built with the same meson QEMU
# itself uses - no network, no system install.
MESON_VENV="$WORK/meson-venv"
MESON_BIN="$MESON_VENV/bin/meson"

# --- QEMU source, pinned and verified (fetched early: its meson wheel is
# needed by the glib build below), then patched with our device.
SRC="$WORK/qemu-src"
if [ ! -f "$SRC/configure" ]; then
    fetch "$QEMU_URL" "$WORK/qemu.tar.xz" "$QEMU_SHA256"
    rm -rf "$SRC"; mkdir -p "$SRC"
    tar -xf "$WORK/qemu.tar.xz" -C "$SRC" --strip-components=1
fi
if [ ! -x "$MESON_BIN" ]; then
    wheel="$SRC/python/wheels/meson-1.11.1-py3-none-any.whl"
    [ -f "$wheel" ] || wheel=$(ls "$SRC"/python/wheels/meson-*.whl 2>/dev/null | head -1)
    [ -n "$wheel" ] || die "the QEMU tarball has no meson wheel"
    "$PYTHON" -m venv "$MESON_VENV" || die "could not create the meson venv"
    "$MESON_VENV/bin/pip" install --quiet --no-index "$wheel"         || die "could not install the shipped meson wheel"
fi
if [ ! -f "$SRC/hw/misc/nv_gsp_standin.c" ]; then
    # Seed a commit only when the tree is not a git repo yet (or is dirty, which
    # `git apply` could otherwise trip over); an already-seeded pristine tree is
    # used as-is. The guard is the device source itself: the combined patch
    # carries both stand-ins, so its presence means the patch is applied.
    if ! ( cd "$SRC" && git rev-parse -q --verify HEAD >/dev/null 2>&1 && \
           [ -z "$(cd "$SRC" && git status --porcelain | head -1)" ] ); then
        ( cd "$SRC" && git init -q . && git add -A && \
          git -c user.name=standin -c user.email=standin@local commit -q -m "qemu $QEMU_VERSION" ) \
          || die "could not seed a git repo in $SRC"
    fi
    ( cd "$SRC" && git apply --whitespace=nowarn "$PATCH" ) \
      || die "the device patch did not apply: re-generate it against QEMU $QEMU_VERSION"
fi

# --- dependencies: the host's glib/pixman when usable (meow with dev packages,
# or a Mac whose homebrew Cellar has them), otherwise the pinned prebuilts plus
# glib and pixman built from pinned sources. Same output either way, and the
# same toure on both hosts.
# A pkgconf binary is needed to *test* for glib/pixman, and the Mac ships no
# system pkg-config: stage the pinned pkgconf (+ libpkgconf) first, when the
# host has none. After that the tiers below can be tested at all.
DEPS_DIR="$WORK/deps"
stage_pkgconf() {
    command -v pkg-config >/dev/null 2>&1 && return 0
    [ -x "$DEPS_DIR/bin/pkgconf" ] && { export PATH="$DEPS_DIR/bin:$PATH"; return 0; }
    mkdir -p "$DEPS_DIR"
    local pins=""
    case "$CONDA_SUBDIR" in
        osx-arm64)
            pins="libpkgconf-3.0.11-h602ebc4_1.conda 46fc29277884a7032dd0a5e04c0ddda90b5a27e9bff4df24b0c9fdd629046789
pkgconf-3.0.11-pkg_config_h06e840c_1.conda c0bf01ae09cc8bd24c230049797b66cd286eec7c3b600c1c7b4ddb01bd051237"
            ;;
        linux-64)
            pins="libpkgconf-3.0.11-hebe6cf0_1.conda 948d0e57ff5ec47ad7dbc118d08d68158d62fb75df140d351eba7d28b982803d
pkgconf-3.0.11-h95173a0_1.conda d8d34c3640d47f8aba17ac5afaf73b8ca2342dfba0f10daad5f1dd8a0300e3e6"
            ;;
    esac
    printf '%s\n' "$pins" > "$WORK/pkgconf-pins.txt"
    while read -r file want; do
        [ -n "$file" ] || continue
        target="$DEPS_DIR/$(basename "$file")"
        for base in $CONDA_BASES; do
            fetch "$base/$file" "$target" "$want" && break
        done
        rm -rf "$DEPS_DIR/x"; mkdir -p "$DEPS_DIR/x"
        "$PYTHON" - "$target" "$DEPS_DIR/x/pkg.tar.zst" <<'PY'
import sys, zipfile
conda, out = sys.argv[1], sys.argv[2]
with zipfile.ZipFile(conda) as z:
    inner = [n for n in z.namelist() if n.startswith("pkg-") and n.endswith(".tar.zst")][0]
    open(out, "wb").write(z.read(inner))
PY
        tar --zstd -xf "$DEPS_DIR/x/pkg.tar.zst" -C "$DEPS_DIR/x"
        cp -R "$DEPS_DIR/x/." "$DEPS_DIR/" 2>/dev/null || true
        rm -rf "$DEPS_DIR/x"
    done < "$WORK/pkgconf-pins.txt"
    [ -x "$DEPS_DIR/bin/pkgconf" ] || die "could not stage pkgconf"
    export PATH="$DEPS_DIR/bin:$PATH"
}
stage_pkgconf

use_host_deps=false
if [ "${DEPS:-auto}" != "pins" ]; then
    if pkg-config --exists glib-2.0 2>/dev/null && pkg-config --exists pixman-1 2>/dev/null; then
        use_host_deps=true
    elif [ "$(uname -s)" = "Darwin" ]; then
        homebrew_glib="$(ls -d /opt/homebrew/Cellar/glib/*/lib/pkgconfig 2>/dev/null | head -1)"
        homebrew_pixman="$(ls -d /opt/homebrew/Cellar/pixman/*/lib/pkgconfig 2>/dev/null | head -1)"
        if [ -n "$homebrew_glib" ] && [ -n "$homebrew_pixman" ]; then
            export PKG_CONFIG_PATH="$homebrew_glib:$homebrew_pixman${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
            if pkg-config --exists glib-2.0 2>/dev/null && pkg-config --exists pixman-1 2>/dev/null; then
                use_host_deps=true
                echo "build-qemu-standin: using the homebrew Cellar's glib/pixman"
            fi
        fi
    fi
fi
if [ "${DEPS:-auto}" = "host" ] && [ "$use_host_deps" = false ]; then
    die "DEPS=host but pkg-config cannot find glib-2.0/pixman-1"
fi
if [ "$use_host_deps" = true ]; then
    echo "build-qemu-standin: using the host's glib/pixman"
fi

if [ "$use_host_deps" = false ]; then
    echo "build-qemu-standin: building glib/pixman from pinned sources plus pinned prebuilts"
    DEPS_DIR="$WORK/deps"
    mkdir -p "$DEPS_DIR"
    pins_file="$WORK/conda-pins.txt"
    printf '%s\n' "$CONDA_PINS" > "$pins_file"
    while read -r file want; do
        [ -n "$file" ] || continue
        target="$DEPS_DIR/$(basename "$file")"
        got=""
        for base in $CONDA_BASES; do
            if fetch "$base/$file" "$target" "$want"; then got=yes; break; fi
        done
        [ -n "$got" ] || die "could not fetch $file from any conda-forge mirror"
        rm -rf "$DEPS_DIR/x"; mkdir -p "$DEPS_DIR/x"
        "$PYTHON" - "$target" "$DEPS_DIR/x/pkg.tar.zst" <<'PY'
import sys, zipfile
conda, out = sys.argv[1], sys.argv[2]
with zipfile.ZipFile(conda) as z:
    inner = [n for n in z.namelist() if n.startswith("pkg-") and n.endswith(".tar.zst")][0]
    open(out, "wb").write(z.read(inner))
PY
        tar --zstd -xf "$DEPS_DIR/x/pkg.tar.zst" -C "$DEPS_DIR/x"
        cp -R "$DEPS_DIR/x/." "$DEPS_DIR/" 2>/dev/null || true
        rm -rf "$DEPS_DIR/x"
        echo "build-qemu-standin: installed $file into $DEPS_DIR"
    done < "$pins_file"

    # pkg-config resolves the rest: put the pinned pkgconf on PATH *before* any
    # meson setup, and point pkg-config at the pins.
    if [ -x "$DEPS_DIR/bin/pkgconf" ] || [ -x "$DEPS_DIR/bin/pkg-config" ]; then
        export PATH="$DEPS_DIR/bin:$PATH"
    fi
    # glib installs its .pc under the multiarch dir (lib/x86_64-linux-gnu/pkgconfig),
    # so glob every */pkgconfig below lib.
    pc_dirs="$( (echo "$DEPS_DIR/lib/pkgconfig" "$DEPS_DIR/share/pkgconfig"; find "$DEPS_DIR/lib" -maxdepth 2 -type d -name pkgconfig 2>/dev/null) | sort -u | paste -sd: -)"
    # The staged conda .pc files carry baked-in conda-feedstock include paths
    # that do not exist here (they break any -Wmissing-include-dirs build), so
    # rewrite their Libs/Cflags to this prefix.
    "$PYTHON" - "$DEPS_DIR" <<'PY'
import glob, os, re, sys
prefix = sys.argv[1]
for pc in glob.glob(os.path.join(prefix, "lib", "**", "pkgconfig", "*.pc"), recursive=True):
    text = open(pc).read()
    if prefix in text:
        continue  # generated by our own glib/pixman build: already correct
    name = os.path.basename(pc)[:-3]
    libflags = "-L{0}/lib".format(prefix)
    cflags = "-I{0}/include".format(prefix)
    if name == "pixman-1":
        libflags += " -lpixman-1"
        cflags = "-I{0}/include/pixman-1".format(prefix)
    text = re.sub(r"^Libs:.*$", "Libs: " + libflags, text, flags=re.M)
    text = re.sub(r"^Libs\.private:.*$", "Libs.private:", text, flags=re.M)
    text = re.sub(r"^Cflags:.*$", "Cflags: " + cflags, text, flags=re.M)
    text = re.sub(r"^Cflags\.private:.*$", "Cflags.private: " + cflags, text, flags=re.M)
    open(pc, "w").write(text)
PY
    export PKG_CONFIG_PATH="$pc_dirs${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
    # PKG_CONFIG_LIBDIR *replaces* the default search paths: without it, macOS's
    # own /usr/lib/pkgconfig/pcre2-8.pc resolves and its /usr/include (a path
    # that does not exist here) fails glib's build with -Wmissing-include-dirs.
    export PKG_CONFIG_LIBDIR="$pc_dirs"

    # intl.pc: glib needs a *real* libintl or it builds the proxy-libintl stub,
    # whose dlopen() leaves the gettext pointers null and QEMU segfaults at
    # startup. glibc exports the gettext symbols, so on Linux "Libs: -lc" is a
    # real libintl; on macOS the homebrew Cellar's gettext is one.
    # A real libintl in $DEPS_DIR/lib: glib links the proxy stub otherwise, and
    # that stub leaves the gettext pointers null so QEMU segfaults at startup.
    # On Linux, glibc exports the gettext symbols, so a forwarding shim built
    # here is a real libintl. On macOS, the homebrew Cellar's gettext is one and
    # is linked in directly.
    mkdir -p "$DEPS_DIR/lib"
    if [ "$(uname -s)" = "Darwin" ]; then
        intl_lib="$(ls -d /opt/homebrew/Cellar/gettext/*/lib/libintl.8.dylib 2>/dev/null | head -1)"
        [ -n "$intl_lib" ] || die "macOS: no homebrew Cellar gettext libintl found - glib needs a real libintl"
        ln -sf "$intl_lib" "$DEPS_DIR/lib/libintl.8.dylib"
        ln -sf libintl.8.dylib "$DEPS_DIR/lib/libintl.dylib"
    else
        cat > "$WORK/intl_shim.c" <<'SHIM'
/* Forward the gettext entry points to libc, which exports them weakly. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <stddef.h>
static void *next(const char *name) { return dlsym(RTLD_NEXT, name); }
char *gettext(const char *m) {
  static char *(*f)(const char *); if (!f) f = next("gettext");
  return f ? f(m) : (char *)m;
}
char *dgettext(const char *d, const char *m) {
  static char *(*f)(const char *, const char *); if (!f) f = next("dgettext");
  return f ? f(d, m) : (char *)m;
}
char *ngettext(const char *m, const char *p, unsigned long n) {
  static char *(*f)(const char *, const char *, unsigned long);
  if (!f) f = next("ngettext");
  return f ? f(m, p, n) : (char *)(n == 1 ? m : p);
}
char *textdomain(const char *d) {
  static char *(*f)(const char *); if (!f) f = next("textdomain");
  return f(d);
}
char *bindtextdomain(const char *d, const char *dir) {
  static char *(*f)(const char *, const char *); if (!f) f = next("bindtextdomain");
  return f ? f(d, dir) : (char *)"/";
}
char *bind_textdomain_codeset(const char *d, const char *c) {
  static char *(*f)(const char *, const char *); if (!f) f = next("bind_textdomain_codeset");
  return f ? f(d, c) : (char *)"";
}
SHIM
        cc -shared -fPIC -O2 -o "$DEPS_DIR/lib/libintl.so.8" "$WORK/intl_shim.c" -ldl             || die "could not build the libintl forwarding shim"
        ln -sf libintl.so.8 "$DEPS_DIR/lib/libintl.so"
    fi
    # meson's builtin "intl" dependency is a link test, so the library must be
    # on the linker search path when glib is configured.
    export LDFLAGS="-L$DEPS_DIR/lib -Wl,-rpath,$DEPS_DIR/lib${LDFLAGS:+ $LDFLAGS}"

    # glib: built from the pinned source (its conda package is hollow here).
    GLIB_SRC="$WORK/glib-src"
    if [ ! -f "$DEPS_DIR/lib/pkgconfig/glib-2.0.pc" ]; then
        fetch "$GLIB_URL" "$WORK/glib.tar.xz" "$GLIB_SHA256"
        rm -rf "$GLIB_SRC"; mkdir -p "$GLIB_SRC"
        tar -xf "$WORK/glib.tar.xz" -C "$GLIB_SRC" --strip-components=1
        "$MESON_BIN" setup "$WORK/glib-build" "$GLIB_SRC" --prefix="$DEPS_DIR" \
            -Dman=false -Ddocumentation=false -Dgtk_doc=false \
            -Dtests=false -Dinstalled_tests=false \
            --force-fallback-for=libpcre2-8,libffi,zlib \
            || die "glib meson setup failed"
        ninja -C "$WORK/glib-build" -j "$JOBS" || die "glib build failed"
        ninja -C "$WORK/glib-build" install || die "glib install failed"
    fi
    # Guard the one failure mode that cost real time: glib must link a REAL
    # libintl. The proxy-libintl stub leaves the gettext pointers null and
    # QEMU segfaults at startup - fail the build, not the later run.
    if nm -a "$DEPS_DIR/lib/libintl.8.dylib" 2>/dev/null | grep -q "g_libintl_bindtextdomain"; then
        die "glib linked the proxy-libintl stub; QEMU would segfault at startup"
    fi
    # On Linux the shim we built is the one to check: glib must not have
    # overwritten it with the stub (same g_libintl_* marker).
    if [ "$(uname -s)" != "Darwin" ] && nm -D "$DEPS_DIR/lib/libintl.so.8" 2>/dev/null | grep -q "g_libintl"; then
        die "glib replaced the libintl shim with the proxy stub; QEMU would segfault at startup"
    fi

    # pixman: the pinned prebuilt above; nothing to build.
    [ -f "$DEPS_DIR/lib/pkgconfig/pixman-1.pc" ] || die "pixman-1.pc missing after the pins"

    if [ -x "$DEPS_DIR/bin/pkgconf" ] || [ -x "$DEPS_DIR/bin/pkg-config" ]; then
        export PATH="$DEPS_DIR/bin:$PATH"
    fi
    # glib installs its .pc under the multiarch dir (lib/x86_64-linux-gnu/pkgconfig),
    # so glob every */pkgconfig below lib.
    pc_dirs="$( (echo "$DEPS_DIR/lib/pkgconfig" "$DEPS_DIR/share/pkgconfig"; find "$DEPS_DIR/lib" -maxdepth 2 -type d -name pkgconfig 2>/dev/null) | sort -u | paste -sd: -)"
    # The staged conda .pc files carry baked-in conda-feedstock include paths
    # that do not exist here (they break any -Wmissing-include-dirs build), so
    # rewrite their Libs/Cflags to this prefix.
    "$PYTHON" - "$DEPS_DIR" <<'PY'
import glob, os, re, sys
prefix = sys.argv[1]
for pc in glob.glob(os.path.join(prefix, "lib", "**", "pkgconfig", "*.pc"), recursive=True):
    text = open(pc).read()
    if prefix in text:
        continue  # generated by our own glib/pixman build: already correct
    name = os.path.basename(pc)[:-3]
    libflags = "-L{0}/lib".format(prefix)
    cflags = "-I{0}/include".format(prefix)
    if name == "pixman-1":
        libflags += " -lpixman-1"
        cflags = "-I{0}/include/pixman-1".format(prefix)
    text = re.sub(r"^Libs:.*$", "Libs: " + libflags, text, flags=re.M)
    text = re.sub(r"^Libs\.private:.*$", "Libs.private:", text, flags=re.M)
    text = re.sub(r"^Cflags:.*$", "Cflags: " + cflags, text, flags=re.M)
    text = re.sub(r"^Cflags\.private:.*$", "Cflags.private: " + cflags, text, flags=re.M)
    open(pc, "w").write(text)
PY
    export PKG_CONFIG_PATH="$pc_dirs${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
    export LD_LIBRARY_PATH="$DEPS_DIR/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
    export DYLD_LIBRARY_PATH="$DEPS_DIR/lib${DYLD_LIBRARY_PATH:+:$DYLD_LIBRARY_PATH}"
fi

# --- configure and build: one target, all default devices on (the gpu-sim
# profiles need edu/pci-testdev/intel-iommu), our device wired in by the patch.
# QEMU's configure writes config-host.mak and drives meson itself (it builds a
# private meson from the wheel in the tarball, ignoring PATH's meson), so this
# is the supported entry point rather than a direct meson setup.
BUILD="$SRC/build"
if [ ! -f "$BUILD/build.ninja" ]; then
    ( cd "$SRC" && ./configure \
        --prefix="$OUT_DIR" \
        --target-list=x86_64-softmmu \
        --python="$PYTHON" \
        ) || die "configure failed"
fi
# The final link can come out without zlib: QEMU's meson resolves a zlib.pc
# whose Libs carry only -L, so the zlib dependency adds nothing to LINK_ARGS and
# libblock's dmg/cloop objects fail with undefined inflate* symbols. Force -lz
# (plus this prefix's -L/-rpath) onto every link line with a reconfigure - this
# is the fix that took the 2026-12-05 meow build from a failed link to a working
# qemu-system-x86_64.
"$MESON_BIN" setup "$BUILD" "$SRC" --reconfigure \
    -Dc_link_args="-lz -L$DEPS_DIR/lib -Wl,-rpath,$DEPS_DIR/lib" \
    || die "meson reconfigure failed"

ninja -C "$BUILD" -j "$JOBS" qemu-system-x86_64
ninja -C "$BUILD" install

# `ninja install` uses the prefix `./configure` was run with, so a reused WORK
# dir whose configure ran for another out-dir installs there instead. Report
# from wherever the binary actually landed rather than failing at the end of a
# successful build.
QEMU_BIN="$OUT_DIR/bin/qemu-system-x86_64"
[ -x "$QEMU_BIN" ] || QEMU_BIN="$BUILD/qemu-system-x86_64"
[ -x "$QEMU_BIN" ] || die "the build produced no qemu-system-x86_64"

echo "build-qemu-standin: installed to $(dirname "$QEMU_BIN")"
echo "the devices are present: amd-gfx-standin=$("$QEMU_BIN" -device help | grep -c amd-gfx-standin) nv-gsp-standin=$("$QEMU_BIN" -device help | grep -c nv-gsp-standin)"
echo "tool version as built:"
"$QEMU_BIN" --version | head -1
echo "run the stand-in profiles with (from $REPO_ROOT):"
echo "  QEMU=$QEMU_BIN cargo run --manifest-path xtask/Cargo.toml -- test --machine gpu-sim-amd"
echo "  QEMU=$QEMU_BIN cargo run --manifest-path xtask/Cargo.toml -- test --machine gpu-sim-nv"