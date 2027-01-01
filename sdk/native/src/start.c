#include <meow/os.h>
#include <limits.h>

typedef void (*hook)(void);
extern hook __init_array_start[], __init_array_end[];
extern hook __fini_array_start[], __fini_array_end[];

void meow_start(intptr_t argc, const char *const *argv) {
    if (argc < 1 || argc > INT_MAX || !argv || !argv[0] || argv[argc])
        meow_exit(126);
    for (hook *p = __init_array_start; p != __init_array_end; ++p)
        (*p)();
    int code = meow_main((int)argc, argv);
    for (hook *p = __fini_array_end; p != __fini_array_start;)
        (*--p)();
    meow_exit(code);
}
