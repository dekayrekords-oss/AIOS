#include <meow/os.h>
#include <meow/memory.h>

/* Exercise the load image, BSS, argv, the process ID and a scheduler round trip. */
static volatile uint32_t initialized = 0x4d454f57;
static volatile uint64_t counter;

int meow_main(int argc, const char *const *argv) {
    if (argc < 1 || !argv[0][0] || argv[argc] || initialized != 0x4d454f57 || counter)
        return 11;
    counter = meow_pid();
    if (!counter || counter > UINT16_MAX || meow_yield() != 0 || meow_pid() != counter)
        return 12;
    char line[] = "xMEOW_C_OK\n";
    memmove(line, line + 1, sizeof(line) - 1);
    if (memcmp(line, "MEOW_C_OK\n", sizeof(line) - 1)) return 13;
    return meow_write(1, line, sizeof(line) - 2) == (int64_t)sizeof(line) - 2 ? 0 : 14;
}
