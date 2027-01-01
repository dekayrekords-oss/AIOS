#!/usr/bin/env bash
set -euo pipefail
if (( $# != 1 )); then echo "usage: $0 OUTPUT_DIRECTORY" >&2; exit 2; fi
here=$(cd -- "$(dirname -- "$0")" && pwd -P)
mkdir -p -- "$1"
for name in meow-c.elf meow-cpp.elf; do
    if [[ -e $1/$name || -L $1/$name ]]; then echo "output already exists: $name" >&2; exit 1; fi
done
bash "$here/compile.sh" "$1/meow-c.elf" "$here/examples/hello.c"
bash "$here/compile.sh" "$1/meow-cpp.elf" "$here/examples/swatch.cpp" "$here/../example.c"
sha256sum -- "$1/meow-c.elf" "$1/meow-cpp.elf"
