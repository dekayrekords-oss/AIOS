#!/usr/bin/env bash
# Build one freestanding program from any mix of C and C++ translation units.
set -euo pipefail
if (( $# < 2 )); then echo "usage: $0 OUT.elf SOURCE..." >&2; exit 2; fi
here=$(cd -- "$(dirname -- "$0")" && pwd -P)
out=$1
shift
if [[ -e $out || -L $out ]]; then echo "output already exists: $out" >&2; exit 1; fi
tmp=$(mktemp -d -- "$(dirname -- "$out")/.meow-build.XXXXXXXX")
trap 'rm -rf -- "$tmp"' EXIT
target=--target=x86_64-unknown-none-elf
common=("$target" -ffreestanding -nostdinc -isystem "$(clang -print-resource-dir)/include"
        -I"$here/include" -I"$here/.." -fno-builtin -fno-stack-protector
        -fno-pic -fno-pie -mno-red-zone -mgeneral-regs-only
        -fno-asynchronous-unwind-tables -fno-unwind-tables
        -fdata-sections -ffunction-sections -Wall -Wextra -Werror -O2)
clang "$target" -c "$here/src/entry.S" -o "$tmp/entry.o"
objects=("$tmp/entry.o")
for file in "$here/src/start.c" "$here/src/os.c" "$here/src/memory.c" "$@"; do
    [[ $file == /* ]] || file=$PWD/$file
    case "$file" in
        *.c) driver=(clang -std=c11) ;;
        *.cc|*.cpp|*.cxx) driver=(clang++ -std=c++17 -fno-exceptions -fno-rtti
            -fuse-init-array -Werror=exit-time-destructors) ;;
        *) echo "expected .c, .cc, .cpp or .cxx: $file" >&2; exit 2 ;;
    esac
    obj="$tmp/${#objects[@]}.o"
    "${driver[@]}" "${common[@]}" -c "$file" -o "$obj"
    objects+=("$obj")
done
ld.lld -m elf_x86_64 -static -z max-page-size=4096 --build-id=none \
    --gc-sections --no-undefined --fatal-warnings -T "$here/src/user.ld" \
    -o "$tmp/app.elf" "${objects[@]}"
python3 -I -B "$here/verify.py" "$tmp/app.elf"
# The temporary directory is on the destination volume. Publish without replacing
# another process's output or exposing a partial link.
ln -T -- "$tmp/app.elf" "$out"
