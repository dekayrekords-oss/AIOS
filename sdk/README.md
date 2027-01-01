# MEOW OS application development

The kernel stays in Rust. Use the [native kit](native/) for freestanding
x86-64 C11 and C++17 applications. The [desktop kit](SDK-1.md) covers the
Swatch message format, trusted picker and source packages. These are separate
interfaces. Compiling an ELF does not install a desktop application.

## Build the two examples

On x86-64 Linux, install Clang, LLD, Python 3, Bash and GNU coreutils. The host
checks also use the system C++ development libraries. From the repository root
run the following commands with an empty destination.

```sh
out=$(mktemp -d)
bash sdk/native/build.sh "$out"
bash sdk/native/check.sh
```

* `meow-c.elf` checks startup arguments, initialized and zeroed storage,
  PID, scheduler yield and memory movement before printing `MEOW_C_OK`.
* `meow-cpp.elf` initializes an object before entry, checks the PID, uses
  scoped destruction and calls the C Swatch handler with a valid and a
  truncated event before printing `MEOW_CPP_OK`.

Both return zero only after the exact console write succeeds. The host checks
compare the syscall numbers with Rust, test wrapper behavior using a stub,
inspect the images, rebuild them in a second directory and exercise rejection
paths. Guest verification must separately see each marker and the kernel's
matching exit status. **Never run these target files as Linux executables.**
MEOW uses different syscall numbers. The loader currently runs embedded
programs. Copying an ELF into a data directory does not launch it.

## Write an application

Save this as `greeting.cpp` and run the command below. Pass more
`.c`, `.cc`, `.cpp` or `.cxx` files after the first to build a mixed program.
The output directory must exist. New images never overwrite existing files.

```cpp
#include <meow/os.hpp>

int meow_main(int argc, const char *const *argv) {
    if (argc < 1 || !argv[0]) return 1;
    return meow::print("Hello from MEOW OS!\n") ? 0 : 2;
}
```

```sh
bash sdk/native/compile.sh greeting.elf greeting.cpp
```

For C, include [meow/os.h](native/include/meow/os.h) and implement the same
`meow_main` signature. [hello.c](native/examples/hello.c) shows a complete
program. Include the header in the translation unit defining the entry point
so C++ uses C linkage. The startup stub passes the kernel's argument vector,
invokes static initializers, calls the entry point, walks finalizers in
reverse order and passes the signed result to the process exit syscall.
Direct `meow_exit` skips the remaining cleanup. Return from `meow_main` for
automatic destruction of local C++ objects.

## Supported interface

The kit targets MEOW syscall ABI v2. It provides console I/O, PID, clock,
yield, sleep, read-only file access, IPC ports and handle closure. Caller
capabilities still apply. Writes accept up to 256 bytes per call. Byte-count
functions return -1 on refusal. Open, port creation and send return
`UINT64_MAX` on refusal. A zero handle is valid. The move-only C++ owner
`meow::handle` closes its resource when it leaves scope. Use `release()` to
transfer responsibility. The clock may return zero before calibration.

The toolchain links a static ELF64 executable at 0x400000 with separate
code, constant and writable pages. Keep the end of the image at or below
0x800000, including BSS. Keep the symbol table. The startup stub uses
System V calling conventions, disables the red zone and targets integer
registers. The kit includes four [memory routines](native/include/meow/memory.h).

This is a freestanding environment. It covers ordinary C functions, C++
classes, templates, scoped destructors and global constructors with trivial
destruction. There is no hosted libc, C++ standard library, heap allocator,
exception runtime, RTTI, thread-local storage, shared library loader or
automatic support for Linux binaries. Avoid dynamic local statics requiring
guard routines. Unsupported runtime calls fail at link time. Use bounded
storage and keep the application's stack small.
