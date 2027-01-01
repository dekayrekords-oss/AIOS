#ifndef MEOW_NATIVE_OS_HPP
#define MEOW_NATIVE_OS_HPP

#include <meow/os.h>

namespace meow {
// Adopt a single owned handle. Moving transfers responsibility for closing it.
class handle {
    meow_handle id_;
public:
    explicit handle(meow_handle id = MEOW_INVALID_HANDLE) noexcept : id_(id) {}
    handle(const handle &) = delete;
    handle &operator=(const handle &) = delete;
    handle(handle &&other) noexcept : id_(other.release()) {}
    handle &operator=(handle &&other) noexcept {
        if (this != &other) {
            reset();
            id_ = other.release();
        }
        return *this;
    }
    ~handle() { reset(); }
    explicit operator bool() const noexcept { return id_ != MEOW_INVALID_HANDLE; }
    meow_handle get() const noexcept { return id_; }
    meow_handle release() noexcept {
        auto old = id_;
        id_ = MEOW_INVALID_HANDLE;
        return old;
    }
    void reset() noexcept {
        if (*this) (void)meow_close(release());
    }
};

template <size_t N>
[[nodiscard]] bool print(const char (&text)[N]) noexcept {
    static_assert(N - 1 <= MEOW_CONSOLE_MAX, "split longer output into separate writes");
    return text[N - 1] == '\0' && meow_write(1, text, N - 1) == static_cast<int64_t>(N - 1);
}
} // namespace meow
#endif
