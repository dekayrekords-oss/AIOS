#include <meow/os.h>

/* Checked against both kernel/src/syscall.rs and user/userlib/src/lib.rs. */
enum operation {
    SYS_EXIT = 0, SYS_WRITE = 1, SYS_READ = 2, SYS_YIELD = 3, SYS_GETPID = 4,
    SYS_IPC_CREATE = 6, SYS_IPC_SEND = 7, SYS_IPC_RECV = 8,
    SYS_HANDLE_CLOSE = 9, SYS_SLEEP = 10, SYS_FILE_OPEN = 12,
    SYS_FILE_READ = 13, SYS_CLOCK_NS = 38
};

extern uint64_t meow_raw3(uint64_t, uint64_t, uint64_t, uint64_t);

static int64_t count(uint64_t result, size_t max) {
    return result <= max && result <= INT64_MAX ? (int64_t)result : -1;
}

int64_t meow_write(uint64_t fd, const void *bytes, size_t len) {
    if ((fd != 1 && fd != 2) || len > MEOW_CONSOLE_MAX || (len && !bytes)) return -1;
    return count(meow_raw3(SYS_WRITE, fd, (uintptr_t)bytes, len), len);
}
int64_t meow_read(void *bytes, size_t len) {
    if (len > MEOW_CONSOLE_MAX || (len && !bytes)) return -1;
    return count(meow_raw3(SYS_READ, 0, (uintptr_t)bytes, len), len);
}
uint64_t meow_pid(void) { return meow_raw3(SYS_GETPID, 0, 0, 0); }
uint64_t meow_clock_ns(void) { return meow_raw3(SYS_CLOCK_NS, 0, 0, 0); }
int meow_yield(void) { return meow_raw3(SYS_YIELD, 0, 0, 0) == 0 ? 0 : -1; }
void meow_sleep_ticks(uint64_t ticks) { (void)meow_raw3(SYS_SLEEP, ticks, 0, 0); }
void meow_exit(int status) {
    (void)meow_raw3(SYS_EXIT, (uint64_t)(int64_t)status, 0, 0);
    __builtin_trap();
}
meow_handle meow_open(const char *path, size_t len) {
    if (!path || !len) return MEOW_INVALID_HANDLE;
    return meow_raw3(SYS_FILE_OPEN, (uintptr_t)path, len, 0);
}
int64_t meow_file_read(meow_handle file, void *bytes, size_t len) {
    if (len && !bytes) return -1;
    return count(meow_raw3(SYS_FILE_READ, file, (uintptr_t)bytes, len), len);
}
meow_handle meow_port_create(void) { return meow_raw3(SYS_IPC_CREATE, 0, 0, 0); }
uint64_t meow_send(meow_handle port, const void *bytes, size_t len) {
    if (len && !bytes) return UINT64_MAX;
    return meow_raw3(SYS_IPC_SEND, port, (uintptr_t)bytes, len);
}
int64_t meow_receive(meow_handle port, void *bytes, size_t len) {
    if (len && !bytes) return -1;
    return count(meow_raw3(SYS_IPC_RECV, port, (uintptr_t)bytes, len), len);
}
int meow_close(meow_handle id) {
    return meow_raw3(SYS_HANDLE_CLOSE, id, 0, 0) == 0 ? 0 : -1;
}
