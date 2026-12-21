/*
 * Copyright 2026 Denial OS / Droidloom Contributors
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 */

#pragma once

#include <cstddef>
#include <cstdint>
#include <vector>

namespace droidloom::vkc2 {

// Reads a bitstream most significant bit first. Reads past the end return
// zero bits and set overrun(), so a parser checks once at the end of a
// syntax structure instead of at every element.
class BitReader {
public:
    BitReader(const uint8_t* data, size_t size) : mData(data), mSize(size) {}

    uint32_t u(unsigned bits) {
        uint32_t value = 0;
        for (unsigned i = 0; i < bits; ++i) {
            value = (value << 1) | bit();
        }
        return value;
    }

    bool flag() { return bit() != 0; }

    // Exp-Golomb ue(v) and se(v).
    uint32_t ue() {
        unsigned zeros = 0;
        while (bit() == 0) {
            if (++zeros > 31 || mOverrun) {
                mOverrun = true;
                return 0;
            }
        }
        if (zeros == 0) {
            return 0;
        }
        return ((1u << zeros) - 1) + u(zeros);
    }

    int32_t se() {
        uint32_t k = ue();
        return (k & 1) ? static_cast<int32_t>((k + 1) / 2) : -static_cast<int32_t>(k / 2);
    }

    // AV1 leb128() and uvlc(), VP9/AV1 su(n).
    uint64_t leb128() {
        uint64_t value = 0;
        for (unsigned i = 0; i < 8; ++i) {
            uint32_t byte = u(8);
            value |= static_cast<uint64_t>(byte & 0x7f) << (i * 7);
            if (!(byte & 0x80)) {
                break;
            }
        }
        return value;
    }

    uint32_t uvlc() {
        unsigned zeros = 0;
        while (!flag()) {
            if (++zeros >= 32 || mOverrun) {
                mOverrun = true;
                return UINT32_MAX;
            }
        }
        return zeros == 0 ? 0 : u(zeros) + (1u << zeros) - 1;
    }

    int32_t su(unsigned bits) {
        int32_t value = static_cast<int32_t>(u(bits));
        int32_t signMask = 1 << (bits - 1);
        if (value & signMask) {
            value -= 2 * signMask;
        }
        return value;
    }

    void skip(size_t bits) {
        mPos += bits;
        if (mPos > mSize * 8) {
            mPos = mSize * 8;
            mOverrun = true;
        }
    }

    void byteAlign() { mPos = (mPos + 7) & ~size_t{7}; }

    size_t position() const { return mPos; }
    size_t bitsLeft() const { return mSize * 8 - mPos; }
    bool overrun() const { return mOverrun; }
    bool byteAligned() const { return (mPos & 7) == 0; }

    // H.264/H.265 more_rbsp_data(): true while bits remain before the
    // rbsp_stop_one_bit.
    bool moreRbspData() const {
        size_t end = mSize;
        while (end > 0 && mData[end - 1] == 0) {
            --end;
        }
        if (end == 0) {
            return false;
        }
        uint8_t last = mData[end - 1];
        unsigned trailing = 0;
        while (!(last & (1u << trailing))) {
            ++trailing;
        }
        size_t stopBit = end * 8 - trailing - 1;
        return mPos < stopBit;
    }

private:
    uint32_t bit() {
        if (mPos >= mSize * 8) {
            mOverrun = true;
            return 0;
        }
        uint32_t value = (mData[mPos >> 3] >> (7 - (mPos & 7))) & 1;
        ++mPos;
        return value;
    }

    const uint8_t* mData;
    size_t mSize;
    size_t mPos = 0;
    bool mOverrun = false;
};

// Removes H.264/H.265 emulation prevention bytes (00 00 03 -> 00 00).
inline std::vector<uint8_t> unescapeRbsp(const uint8_t* data, size_t size) {
    std::vector<uint8_t> out;
    out.reserve(size);
    unsigned zeros = 0;
    for (size_t i = 0; i < size; ++i) {
        uint8_t byte = data[i];
        if (zeros >= 2 && byte == 3) {
            zeros = 0;
            continue;
        }
        zeros = byte == 0 ? zeros + 1 : 0;
        out.push_back(byte);
    }
    return out;
}

// One NAL unit of an Annex B byte stream, without its start code.
struct NalUnit {
    const uint8_t* data;
    size_t size;
};

// Splits an Annex B byte stream at its start codes.
inline std::vector<NalUnit> splitAnnexB(const uint8_t* data, size_t size) {
    std::vector<NalUnit> nals;
    size_t i = 0;
    size_t start = SIZE_MAX;
    while (i + 2 < size) {
        if (data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1) {
            if (start != SIZE_MAX) {
                size_t end = i;
                while (end > start && data[end - 1] == 0) {
                    --end;
                }
                if (end > start) {
                    nals.push_back({ data + start, end - start });
                }
            }
            i += 3;
            start = i;
            continue;
        }
        ++i;
    }
    if (start != SIZE_MAX && start < size) {
        nals.push_back({ data + start, size - start });
    }
    return nals;
}

}  // namespace droidloom::vkc2
