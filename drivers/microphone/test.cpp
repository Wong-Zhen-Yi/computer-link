#include "Timeline.hpp"
#include <cassert>
#include <array>

int main() {
    Timeline audio{};
    constexpr int delay = 2048;
    constexpr int wrap = 16384;
    std::array<uint32_t, 4> source{0x7fff8000, 0xffff0001, 0x12345678, 0xdeadbeef};
    std::array<uint32_t, 4> result = source;
    const decltype(result) silence{};
    const auto bytes = static_cast<unsigned>(sizeof(result));
    audio.read(-10, result.data(), bytes);
    assert(result == silence);
    audio.write(wrap - 2, source.data(), bytes);
    audio.read(wrap - 2 + delay, result.data(), bytes);
    assert(result == source);
    // Reading does not consume the data. A second client can use smaller blocks.
    audio.read(wrap + delay, result.data(), 8);
    assert(result[0] == source[2] && result[1] == source[3]);
    audio.read(2 * wrap - 2 + delay, result.data(), bytes);
    assert(result == silence);
    audio.write(2 * wrap - 2, source.data(), bytes);
    audio.read(wrap - 2 + delay, result.data(), bytes);
    assert(result == silence);
    audio.reset();
    audio.read(2 * wrap - 2 + delay, result.data(), bytes);
    assert(result == silence);
    // Long uptime, a non-frame-aligned request and a guard against overrun.
    const int64_t start = 1LL << 38;
    audio.write(start, source.data(), 7);
    result.fill(0xffffffff);
    audio.read(start + delay, result.data(), 7);
    assert(result[0] == source[0] && result[1] == 0xff000000 && result[2] == 0xffffffff);
}
