#include <meow/os.hpp>
#include <app_v1.h>

// Must run before meow_main via the linked C++ initialization array.
static const uint64_t startup_pid = meow_pid();

namespace {
class scope_check {
    unsigned &count;
public:
    explicit scope_check(unsigned &value) : count(value) { ++count; }
    ~scope_check() { ++count; }
};
}

int meow_main(int argc, const char *const *argv) {
    if (argc < 1 || !argv[0][0] || argv[argc] || !startup_pid ||
        startup_pid > UINT16_MAX || startup_pid != meow_pid()) return 21;
    unsigned visits = 0;
    {
        scope_check checked(visits);
        // Exercise the real C desktop-kit client from a C++ translation unit.
        uint8_t event[M_HEADER] = {1, 0, M_OPEN, 0, M_HEADER};
        event[8] = static_cast<uint8_t>(startup_pid);
        event[9] = static_cast<uint8_t>(startup_pid >> 8);
        event[16] = 1;
        event[24] = 80;
        event[28] = 25;
        uint8_t answer[M_HEADER] = {};
        if (visits != 1 || !swatch(event, sizeof(event), answer) ||
            answer[2] != M_FILL || m_word(answer + 8) != startup_pid ||
            m_word(answer + 24) != 0x142f43u) return 22;
        if (swatch(event, sizeof(event) - 1, answer)) return 23;
    }
    if (visits != 2) return 24;
    return meow::print("MEOW_CPP_OK\n") ? 0 : 25;
}
