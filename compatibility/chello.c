/* Phase 7 C-ABI smoke test.
 *
 * This program is compiled as a static x86_64 ET_DYN (PIE) ELF with
 * _start as the entry point. It calls aios_syscall directly (no libc)
 * to print a message via the serial console (SYS_WRITE to fd=1/STDOUT),
 * then exits with status 0.
 */
#include <stdint.h>

/* Syscall ABI v1 — must match kernel/src/syscall.rs */
#define SYS_EXIT  0
#define SYS_WRITE 1
#define SYS_YIELD 3

typedef uint64_t (*syscall_fn)(uint64_t n, uint64_t a0, uint64_t a1, uint64_t a2);

/* The kernel binds this symbol to its in-kernel dispatch function. */
extern uint64_t aios_syscall(uint64_t n, uint64_t a0, uint64_t a1, uint64_t a2);

void _start(void) {
    const char msg[] = "hello from c abi\n";
    /* SYS_WRITE(fd=1, buf=msg, len=16) */
    aios_syscall(SYS_WRITE, 1, (uint64_t)(uintptr_t)msg, sizeof(msg) - 1);
    /* SYS_EXIT(0) */
    aios_syscall(SYS_EXIT, 0, 0, 0);
    /* Should never reach here */
    for (;;) {
        aios_syscall(SYS_YIELD, 0, 0, 0);
    }
}
