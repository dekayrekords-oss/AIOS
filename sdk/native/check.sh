#!/usr/bin/env bash
# Run on a Linux host. The target programs themselves run only in MEOW OS.
set -euo pipefail
cd -- "$(dirname -- "$0")"
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
clang --version | head -n 1
ld.lld --version
bash build.sh "$tmp/first build"
bash build.sh "$tmp/second"
for image in meow-c.elf meow-cpp.elf; do
    cmp "$tmp/first build/$image" "$tmp/second/$image"
done
if bash build.sh "$tmp/second" >"$tmp/existing.log" 2>&1; then exit 1; fi
grep -q 'output already exists' "$tmp/existing.log"
python3 -I -B tests/check.py "$tmp/second/meow-c.elf" "$tmp/second/meow-cpp.elf"

# Rename memory helpers so the host C library cannot satisfy the test calls.
opts=(-Iinclude -Wall -Wextra -Werror -O2 -fno-builtin -Dmemcpy=kit_copy
      -Dmemmove=kit_move -Dmemcmp=kit_compare -Dmemset=kit_fill)
clang -std=c11 "${opts[@]}" -c src/os.c -o "$tmp/os.o"
clang -std=c11 "${opts[@]}" -c src/memory.c -o "$tmp/memory.o"
clang++ -std=c++17 "${opts[@]}" tests/wrappers.cpp "$tmp/os.o" "$tmp/memory.o" -o "$tmp/wrappers"
"$tmp/wrappers"
echo MEOW_WRAPPERS_OK

# Test the standalone developer command on a tiny application, then make
# sure omitted symbols and unsupported TLS cannot yield a runnable image.
cat > "$tmp/min.c" <<'C'
#include <meow/os.h>
int meow_main(int n, const char *const *args) { return n && args[0] ? 0 : 1; }
C
bash compile.sh "$tmp/min.elf" "$tmp/min.c"
cat > "$tmp/bad.c" <<'C'
extern int missing(void);
int meow_main(void) { return missing(); }
C
cat > "$tmp/tls.c" <<'C'
_Thread_local volatile int x;
int meow_main(void) { return ++x; }
C
for name in bad tls; do
    if bash compile.sh "$tmp/$name.elf" "$tmp/$name.c" >"$tmp/$name.log" 2>&1; then
        echo "accepted $name" >&2
        exit 1
    fi
    test ! -e "$tmp/$name.elf"
    cat "$tmp/$name.log"
done
grep -q 'undefined symbol: missing' "$tmp/bad.log"
grep -q 'native SDK does not support TLS' "$tmp/tls.log"
echo MEOW_NATIVE_SDK_OK
