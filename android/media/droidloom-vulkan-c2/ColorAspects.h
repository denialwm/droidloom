/*
 * Copyright 2026 Denial OS / Droidloom Contributors
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 */

#pragma once

#include <cstdint>

#include <C2Config.h>

namespace droidloom::vkc2 {

// Codec2 color aspects from the ISO/IEC 23091-2 code points H.264, H.265,
// VP9 (through its color space) and AV1 signal.
inline C2StreamColorAspectsInfo::input isoColorAspects(bool present, uint32_t primaries,
                                                       uint32_t transfer, uint32_t matrix,
                                                       bool fullRange) {
    C2StreamColorAspectsInfo::input aspects(0u, fullRange ? C2Color::RANGE_FULL
                                                          : C2Color::RANGE_LIMITED,
                                            C2Color::PRIMARIES_UNSPECIFIED,
                                            C2Color::TRANSFER_UNSPECIFIED,
                                            C2Color::MATRIX_UNSPECIFIED);
    if (!present) {
        return aspects;
    }
    switch (primaries) {
        case 1: aspects.primaries = C2Color::PRIMARIES_BT709; break;
        case 4: aspects.primaries = C2Color::PRIMARIES_BT470_M; break;
        case 5: aspects.primaries = C2Color::PRIMARIES_BT601_625; break;
        case 6:
        case 7: aspects.primaries = C2Color::PRIMARIES_BT601_525; break;
        case 8: aspects.primaries = C2Color::PRIMARIES_GENERIC_FILM; break;
        case 9: aspects.primaries = C2Color::PRIMARIES_BT2020; break;
        case 11: aspects.primaries = C2Color::PRIMARIES_RP431; break;
        case 12: aspects.primaries = C2Color::PRIMARIES_EG432; break;
        case 22: aspects.primaries = C2Color::PRIMARIES_EBU3213; break;
        case 2: break;
        default: aspects.primaries = C2Color::PRIMARIES_OTHER; break;
    }
    switch (transfer) {
        case 1:
        case 6:
        case 14:
        case 15: aspects.transfer = C2Color::TRANSFER_170M; break;
        case 4: aspects.transfer = C2Color::TRANSFER_GAMMA22; break;
        case 5: aspects.transfer = C2Color::TRANSFER_GAMMA28; break;
        case 7: aspects.transfer = C2Color::TRANSFER_240M; break;
        case 8: aspects.transfer = C2Color::TRANSFER_LINEAR; break;
        case 11: aspects.transfer = C2Color::TRANSFER_XVYCC; break;
        case 12: aspects.transfer = C2Color::TRANSFER_BT1361; break;
        case 13: aspects.transfer = C2Color::TRANSFER_SRGB; break;
        case 16: aspects.transfer = C2Color::TRANSFER_ST2084; break;
        case 17: aspects.transfer = C2Color::TRANSFER_ST428; break;
        case 18: aspects.transfer = C2Color::TRANSFER_HLG; break;
        case 2: break;
        default: aspects.transfer = C2Color::TRANSFER_OTHER; break;
    }
    switch (matrix) {
        case 1: aspects.matrix = C2Color::MATRIX_BT709; break;
        case 4: aspects.matrix = C2Color::MATRIX_FCC47_73_682; break;
        case 5:
        case 6: aspects.matrix = C2Color::MATRIX_BT601; break;
        case 7: aspects.matrix = C2Color::MATRIX_240M; break;
        case 9: aspects.matrix = C2Color::MATRIX_BT2020; break;
        case 10: aspects.matrix = C2Color::MATRIX_BT2020_CONSTANT; break;
        case 2: break;
        default: aspects.matrix = C2Color::MATRIX_OTHER; break;
    }
    return aspects;
}

}  // namespace droidloom::vkc2
