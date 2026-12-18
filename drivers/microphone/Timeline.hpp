#pragma once

#include <stdint.h>
#include <string.h>
#include <atomic>

// Both endpoints use 48 kHz interleaved stereo signed 16-bit PCM. A timestamp
// identifies a frame independently of callback order, ring wraps and readers.
// No locks, allocation, file I/O or process communication on the audio thread.
class Timeline {
    static constexpr uint64_t capacity = 16384;
    static constexpr int64_t delay = 2048; // 42.7 ms for output/input scheduling skew

    // Each word contains a stereo frame and the revolution of the ring in
    // which it was written. Missing, stale and unwritten frames read as zero.
    static uint64_t tag(uint64_t frame) { return (frame / capacity + 1) << 32; }

    static_assert(std::atomic<uint64_t>::is_always_lock_free);
    std::atomic<uint64_t> slots[capacity]{};
    void store(unsigned i, uint64_t value) { slots[i].store(value, std::memory_order_relaxed); }
    uint64_t load(unsigned i) { return slots[i].load(std::memory_order_relaxed); }

public:
    void reset() {
        for (unsigned i = 0; i < capacity; ++i) store(i, 0);
    }

    void write(int64_t frame, const void* input, unsigned bytes) {
        auto src = static_cast<const uint8_t*>(input);
        for (; bytes >= 4; bytes -= 4, src += 4, ++frame) {
            if (frame < 0) continue;
            uint32_t pcm;
            memcpy(&pcm, src, sizeof(pcm));
            store(static_cast<unsigned>(frame % capacity), tag(frame) | pcm);
        }
    }

    void read(int64_t frame, void* output, unsigned bytes) {
        auto dst = static_cast<uint8_t*>(output);
        frame -= delay;
        for (; bytes >= 4; bytes -= 4, dst += 4, ++frame) {
            uint32_t pcm = 0;
            if (frame >= 0) {
                const auto value = load(static_cast<unsigned>(frame % capacity));
                if ((value >> 32) == (tag(frame) >> 32)) pcm = static_cast<uint32_t>(value);
            }
            memcpy(dst, &pcm, sizeof(pcm));
        }
        if (bytes) memset(dst, 0, bytes);
    }
};
