#ifndef MEOW_NATIVE_OS_H
#define MEOW_NATIVE_OS_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define MEOW_NATIVE_SDK_VERSION 1
#define MEOW_SYSCALL_ABI 2
#define MEOW_CONSOLE_MAX 256u
#define MEOW_INVALID_HANDLE UINT64_MAX
typedef uint64_t meow_handle;

/* Implement this in one translation unit. Return the desired process status. */
int meow_main(int argc, const char *const *argv);

/* One write is atomic at the syscall boundary. Stdout = 1, stderr = 2.
 * Counts return -1 on refusal. Buffer lengths are bytes, excluding any NUL. */
int64_t meow_write(uint64_t fd, const void *bytes, size_t length);
int64_t meow_read(void *bytes, size_t capacity);
uint64_t meow_pid(void);
uint64_t meow_clock_ns(void);
int meow_yield(void);
void meow_sleep_ticks(uint64_t ticks);
void meow_exit(int status) __attribute__((noreturn));

/* The kernel enforces capabilities and the caller owns successful handles.
 * A handle or message ID may be zero. UINT64_MAX denotes rejection. */
meow_handle meow_open(const char *path, size_t length);
int64_t meow_file_read(meow_handle file, void *bytes, size_t capacity);
meow_handle meow_port_create(void);
uint64_t meow_send(meow_handle port, const void *bytes, size_t length);
int64_t meow_receive(meow_handle port, void *bytes, size_t capacity);
int meow_close(meow_handle handle);

#ifdef __cplusplus
}
#endif
#endif
