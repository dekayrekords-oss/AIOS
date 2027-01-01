// Host-side argument and error tests. No target syscall is executed here.
#include <assert.h>
#include <meow/os.hpp>
#include <meow/memory.h>

namespace {
struct call {
    uint64_t op, a, b, c, result;
};
call expected;
bool pending;

void expect(uint64_t op, uint64_t a, uint64_t b, uint64_t c, uint64_t result) {
    assert(!pending);
    expected = {op, a, b, c, result};
    pending = true;
}
}

extern "C" uint64_t meow_raw3(uint64_t op, uint64_t a, uint64_t b, uint64_t c) {
    assert(pending && op == expected.op && a == expected.a &&
           b == expected.b && c == expected.c);
    pending = false;
    return expected.result;
}

int main() {
    char data[257] = "abc";
    const auto ptr = reinterpret_cast<uintptr_t>(data);
    constexpr uint64_t refused = UINT64_MAX;
    static_assert(MEOW_CONSOLE_MAX == 256 && MEOW_SYSCALL_ABI == 2);
    assert(meow_write(1, data, 257) == -1 && meow_write(3, data, 2) == -1);
    assert(meow_read(nullptr, 1) == -1 && meow_read(data, 257) == -1);
    assert(meow_open(nullptr, 1) == refused && meow_file_read(0, nullptr, 1) == -1);
    assert(meow_send(1, nullptr, 1) == refused && meow_receive(1, nullptr, 1) == -1);
    expect(1, 2, ptr, 256, 256);
    assert(meow_write(2, data, 256) == 256);
    expect(1, 1, ptr, 3, refused);
    assert(meow_write(1, data, 3) == -1);
    expect(2, 0, ptr, 5, 6);
    assert(meow_read(data, 5) == -1);
    expect(2, 0, ptr, 5, 2);
    assert(meow_read(data, 5) == 2);
    expect(3, 0, 0, 0, 0);
    assert(!meow_yield());
    expect(4, 0, 0, 0, 91);
    assert(meow_pid() == 91);
    expect(10, 119, 0, 0, 0);
    meow_sleep_ticks(119);
    expect(38, 0, 0, 0, 1ULL << 51);
    assert(meow_clock_ns() == 1ULL << 51);
    expect(12, ptr, 3, 0, 0);
    {
        meow::handle first(meow_open(data, 3));
        assert(first && first.get() == 0);
        expect(13, 0, ptr, 256, 34);
        assert(meow_file_read(first.get(), data, 256) == 34);
        meow::handle second(static_cast<meow::handle &&>(first));
        assert(!first && second);
        expect(6, 0, 0, 0, 77);
        meow::handle port(meow_port_create());
        expect(7, 77, ptr, 3, 41);
        assert(meow_send(port.get(), data, 3) == 41);
        expect(8, 77, ptr, 256, 0);
        assert(meow_receive(port.get(), data, 256) == 0);
        expect(9, 0, 0, 0, 0);
        second = static_cast<meow::handle &&>(port);
        assert(!port && second.get() == 77);
        expect(9, 77, 0, 0, 0);
    }
    assert(!pending);
    meow::handle released(123);
    assert(released.release() == 123 && !released);
    expect(9, 123, 0, 0, refused);
    assert(meow_close(123) == -1 && !pending);

    assert(memcpy(data, "abcdef", 7) == data);
    assert(memmove(data + 1, data, 5) == data + 1);
    assert(memcmp(data, "aabcde", 7) == 0);
    assert(memmove(data, data + 1, 5) == data);
    assert(memcmp(data, "abcdee", 7) == 0);
    assert(memset(data, 255, 1) == data && memcmp(data, "x", 1) > 0);
    assert(!memcmp(data, data, 0) && !memcmp(data + 1, "bcdee", 6));
}
