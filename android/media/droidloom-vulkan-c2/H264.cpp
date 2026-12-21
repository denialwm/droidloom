/*
 * Copyright 2026 Denial OS / Droidloom Contributors
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 */

#define LOG_TAG "DroidloomVkH264"

#include "H264.h"

#include <algorithm>
#include <cstring>

#include <log/log.h>

#include "BitReader.h"
#include "ColorAspects.h"

namespace droidloom::vkc2 {

namespace {

constexpr uint32_t kNalSlice = 1;
constexpr uint32_t kNalIdr = 5;
constexpr uint32_t kNalSps = 7;
constexpr uint32_t kNalPps = 8;

constexpr uint32_t kSliceP = 0;
constexpr uint32_t kSliceB = 1;
constexpr uint32_t kSliceI = 2;
constexpr uint32_t kSliceSp = 3;
constexpr uint32_t kSliceSi = 4;

bool highProfile(uint32_t profile) {
    switch (profile) {
        case 100: case 110: case 122: case 244: case 44: case 83: case 86:
        case 118: case 128: case 138: case 139: case 134: case 135:
            return true;
        default:
            return false;
    }
}

// Reads one scaling_list() in bitstream (zigzag) order, the order Vulkan
// takes. Returns true when the list says "use the default matrix".
bool readScalingList(BitReader& br, uint8_t* list, unsigned size) {
    int32_t lastScale = 8;
    int32_t nextScale = 8;
    bool useDefault = false;
    for (unsigned j = 0; j < size; ++j) {
        if (nextScale != 0) {
            int32_t delta = br.se();
            nextScale = (lastScale + delta + 256) % 256;
            useDefault = (j == 0 && nextScale == 0);
        }
        list[j] = static_cast<uint8_t>(nextScale == 0 ? lastScale : nextScale);
        lastScale = list[j];
    }
    return useDefault;
}

void readScalingLists(BitReader& br, unsigned count, StdVideoH264ScalingLists* lists) {
    for (unsigned i = 0; i < count && i < 12; ++i) {
        if (!br.flag()) {
            continue;
        }
        lists->scaling_list_present_mask |= 1u << i;
        bool useDefault = i < 6 ? readScalingList(br, lists->ScalingList4x4[i], 16)
                                : readScalingList(br, lists->ScalingList8x8[i - 6], 64);
        if (useDefault) {
            lists->use_default_scaling_matrix_mask |= 1u << i;
        }
    }
}

void skipHrd(BitReader& br) {
    uint32_t cpbCount = br.ue() + 1;
    br.u(4);
    br.u(4);
    for (uint32_t i = 0; i < cpbCount && !br.overrun(); ++i) {
        br.ue();
        br.ue();
        br.flag();
    }
    br.u(5);
    br.u(5);
    br.u(5);
    br.u(5);
}

StdVideoH264LevelIdc levelIdc(uint32_t level) {
    switch (level) {
        case 9: case 10: return STD_VIDEO_H264_LEVEL_IDC_1_0;
        case 11: return STD_VIDEO_H264_LEVEL_IDC_1_1;
        case 12: return STD_VIDEO_H264_LEVEL_IDC_1_2;
        case 13: return STD_VIDEO_H264_LEVEL_IDC_1_3;
        case 20: return STD_VIDEO_H264_LEVEL_IDC_2_0;
        case 21: return STD_VIDEO_H264_LEVEL_IDC_2_1;
        case 22: return STD_VIDEO_H264_LEVEL_IDC_2_2;
        case 30: return STD_VIDEO_H264_LEVEL_IDC_3_0;
        case 31: return STD_VIDEO_H264_LEVEL_IDC_3_1;
        case 32: return STD_VIDEO_H264_LEVEL_IDC_3_2;
        case 40: return STD_VIDEO_H264_LEVEL_IDC_4_0;
        case 41: return STD_VIDEO_H264_LEVEL_IDC_4_1;
        case 42: return STD_VIDEO_H264_LEVEL_IDC_4_2;
        case 50: return STD_VIDEO_H264_LEVEL_IDC_5_0;
        case 51: return STD_VIDEO_H264_LEVEL_IDC_5_1;
        case 52: return STD_VIDEO_H264_LEVEL_IDC_5_2;
        case 60: return STD_VIDEO_H264_LEVEL_IDC_6_0;
        case 61: return STD_VIDEO_H264_LEVEL_IDC_6_1;
        default: return STD_VIDEO_H264_LEVEL_IDC_6_2;
    }
}

// MaxDpbMbs of Table A-1.
uint32_t maxDpbMbs(uint32_t level) {
    switch (level) {
        case 9: case 10: case 11: return 396;
        case 12: case 13: case 20: return 2376;
        case 21: return 4752;
        case 22: case 30: return 8100;
        case 31: return 18000;
        case 32: return 20480;
        case 40: case 41: return 32768;
        case 42: return 34816;
        case 50: return 110400;
        case 51: case 52: return 184320;
        default: return 696320;
    }
}

}  // namespace

H264Codec::H264Codec() {
    mProfile.sType = VK_STRUCTURE_TYPE_VIDEO_DECODE_H264_PROFILE_INFO_KHR;
    mProfile.pictureLayout = VK_VIDEO_DECODE_H264_PICTURE_LAYOUT_PROGRESSIVE_KHR;
}

H264Codec::~H264Codec() = default;

bool H264Codec::parseSps(const uint8_t* data, size_t size) {
    std::vector<uint8_t> rbsp = unescapeRbsp(data + 1, size - 1);
    BitReader br(rbsp.data(), rbsp.size());
    auto sps = std::make_unique<Sps>();
    sps->raw.assign(data, data + size);
    StdVideoH264SequenceParameterSet& s = sps->std;

    uint32_t profile = br.u(8);
    uint32_t constraints = br.u(8);
    uint32_t level = br.u(8);
    uint32_t id = br.ue();
    if (id >= mSps.size()) {
        return false;
    }
    s.profile_idc = static_cast<StdVideoH264ProfileIdc>(profile);
    s.flags.constraint_set0_flag = (constraints >> 7) & 1;
    s.flags.constraint_set1_flag = (constraints >> 6) & 1;
    s.flags.constraint_set2_flag = (constraints >> 5) & 1;
    s.flags.constraint_set3_flag = (constraints >> 4) & 1;
    s.flags.constraint_set4_flag = (constraints >> 3) & 1;
    s.flags.constraint_set5_flag = (constraints >> 2) & 1;
    s.level_idc = levelIdc(level);
    s.seq_parameter_set_id = static_cast<uint8_t>(id);
    s.chroma_format_idc = STD_VIDEO_H264_CHROMA_FORMAT_IDC_420;
    if (highProfile(profile)) {
        uint32_t chroma = br.ue();
        s.chroma_format_idc = static_cast<StdVideoH264ChromaFormatIdc>(chroma);
        if (chroma == 3) {
            s.flags.separate_colour_plane_flag = br.flag();
        }
        s.bit_depth_luma_minus8 = static_cast<uint8_t>(br.ue());
        s.bit_depth_chroma_minus8 = static_cast<uint8_t>(br.ue());
        s.flags.qpprime_y_zero_transform_bypass_flag = br.flag();
        s.flags.seq_scaling_matrix_present_flag = br.flag();
        if (s.flags.seq_scaling_matrix_present_flag) {
            readScalingLists(br, chroma != 3 ? 8 : 12, &sps->scaling);
        }
    }
    s.pScalingLists = &sps->scaling;
    s.log2_max_frame_num_minus4 = static_cast<uint8_t>(br.ue());
    s.pic_order_cnt_type = static_cast<StdVideoH264PocType>(br.ue());
    if (s.pic_order_cnt_type == STD_VIDEO_H264_POC_TYPE_0) {
        s.log2_max_pic_order_cnt_lsb_minus4 = static_cast<uint8_t>(br.ue());
    } else if (s.pic_order_cnt_type == STD_VIDEO_H264_POC_TYPE_1) {
        s.flags.delta_pic_order_always_zero_flag = br.flag();
        s.offset_for_non_ref_pic = br.se();
        s.offset_for_top_to_bottom_field = br.se();
        uint32_t cycle = br.ue();
        if (cycle > 255) {
            return false;
        }
        s.num_ref_frames_in_pic_order_cnt_cycle = static_cast<uint8_t>(cycle);
        for (uint32_t i = 0; i < cycle; ++i) {
            sps->offsetForRefFrame[i] = br.se();
        }
    } else if (s.pic_order_cnt_type != STD_VIDEO_H264_POC_TYPE_2) {
        return false;
    }
    s.pOffsetForRefFrame = sps->offsetForRefFrame.data();
    s.max_num_ref_frames = static_cast<uint8_t>(std::min(br.ue(), 16u));
    s.flags.gaps_in_frame_num_value_allowed_flag = br.flag();
    s.pic_width_in_mbs_minus1 = br.ue();
    s.pic_height_in_map_units_minus1 = br.ue();
    s.flags.frame_mbs_only_flag = br.flag();
    if (!s.flags.frame_mbs_only_flag) {
        s.flags.mb_adaptive_frame_field_flag = br.flag();
    }
    s.flags.direct_8x8_inference_flag = br.flag();
    s.flags.frame_cropping_flag = br.flag();
    if (s.flags.frame_cropping_flag) {
        s.frame_crop_left_offset = br.ue();
        s.frame_crop_right_offset = br.ue();
        s.frame_crop_top_offset = br.ue();
        s.frame_crop_bottom_offset = br.ue();
    }
    // The driver needs nothing from the VUI; it gives display order limits
    // and color.
    if (br.flag()) {
        if (br.flag()) {
            if (br.u(8) == 255) {
                br.u(16);
                br.u(16);
            }
        }
        if (br.flag()) {
            br.flag();
        }
        if (br.flag()) {
            br.u(3);
            sps->fullRange = br.flag();
            sps->colourDescription = br.flag();
            if (sps->colourDescription) {
                sps->primaries = br.u(8);
                sps->transfer = br.u(8);
                sps->matrix = br.u(8);
            }
        }
        if (br.flag()) {
            br.ue();
            br.ue();
        }
        if (br.flag()) {
            br.u(32);
            br.u(32);
            br.flag();
        }
        bool nalHrd = br.flag();
        if (nalHrd) {
            skipHrd(br);
        }
        bool vclHrd = br.flag();
        if (vclHrd) {
            skipHrd(br);
        }
        if (nalHrd || vclHrd) {
            br.flag();
        }
        br.flag();
        if (br.flag()) {
            br.flag();
            br.ue();
            br.ue();
            br.ue();
            br.ue();
            sps->maxNumReorderFrames = br.ue();
            sps->maxDecFrameBuffering = br.ue();
            sps->vuiBitstreamRestriction = !br.overrun();
        }
    }
    if (br.overrun() && !sps->vuiBitstreamRestriction) {
        // A truncated VUI still leaves a usable sequence header.
        ALOGW("SPS %u ends early; display order limits come from the level", id);
    }

    auto& slot = mSps[id];
    if (!slot || slot->raw != sps->raw) {
        slot = std::move(sps);
        mParametersDirty = true;
    }
    return true;
}

bool H264Codec::parsePps(const uint8_t* data, size_t size) {
    std::vector<uint8_t> rbsp = unescapeRbsp(data + 1, size - 1);
    BitReader br(rbsp.data(), rbsp.size());
    auto pps = std::make_unique<Pps>();
    pps->raw.assign(data, data + size);
    StdVideoH264PictureParameterSet& p = pps->std;

    uint32_t id = br.ue();
    uint32_t spsId = br.ue();
    if (id >= mPps.size() || spsId >= mSps.size()) {
        return false;
    }
    p.pic_parameter_set_id = static_cast<uint8_t>(id);
    p.seq_parameter_set_id = static_cast<uint8_t>(spsId);
    p.flags.entropy_coding_mode_flag = br.flag();
    p.flags.bottom_field_pic_order_in_frame_present_flag = br.flag();
    pps->numSliceGroups = br.ue() + 1;
    if (pps->numSliceGroups > 1) {
        // Flexible macroblock ordering: no Vulkan decoder takes it.
        ALOGW("PPS %u uses slice groups; not decodable", id);
        return false;
    }
    p.num_ref_idx_l0_default_active_minus1 = static_cast<uint8_t>(br.ue());
    p.num_ref_idx_l1_default_active_minus1 = static_cast<uint8_t>(br.ue());
    p.flags.weighted_pred_flag = br.flag();
    p.weighted_bipred_idc = static_cast<StdVideoH264WeightedBipredIdc>(br.u(2));
    p.pic_init_qp_minus26 = static_cast<int8_t>(br.se());
    p.pic_init_qs_minus26 = static_cast<int8_t>(br.se());
    p.chroma_qp_index_offset = static_cast<int8_t>(br.se());
    p.flags.deblocking_filter_control_present_flag = br.flag();
    p.flags.constrained_intra_pred_flag = br.flag();
    p.flags.redundant_pic_cnt_present_flag = br.flag();
    p.second_chroma_qp_index_offset = p.chroma_qp_index_offset;
    if (br.moreRbspData()) {
        p.flags.transform_8x8_mode_flag = br.flag();
        p.flags.pic_scaling_matrix_present_flag = br.flag();
        if (p.flags.pic_scaling_matrix_present_flag) {
            uint32_t chroma = mSps[spsId] ? mSps[spsId]->std.chroma_format_idc : 1;
            unsigned count = 6 + (chroma != 3 ? 2 : 6) * p.flags.transform_8x8_mode_flag;
            readScalingLists(br, count, &pps->scaling);
        }
        p.second_chroma_qp_index_offset = static_cast<int8_t>(br.se());
    }
    p.pScalingLists = &pps->scaling;
    if (br.overrun()) {
        return false;
    }

    auto& slot = mPps[id];
    if (!slot || slot->raw != pps->raw) {
        slot = std::move(pps);
        mParametersDirty = true;
    }
    return true;
}

bool H264Codec::parseSliceHeader(const uint8_t* data, size_t size, uint32_t nalType,
                                 SliceHeader* h) {
    // The slice header is short: unescape only its start.
    std::vector<uint8_t> rbsp = unescapeRbsp(data + 1, std::min<size_t>(size - 1, 1024));
    BitReader br(rbsp.data(), rbsp.size());
    h->nalRefIdc = (data[0] >> 5) & 3;
    h->idr = nalType == kNalIdr;
    h->firstMb = br.ue();
    h->sliceType = br.ue() % 5;
    h->ppsId = br.ue();
    if (h->ppsId >= mPps.size() || !mPps[h->ppsId]) {
        return false;
    }
    const Pps& pps = *mPps[h->ppsId];
    if (!mSps[pps.std.seq_parameter_set_id]) {
        return false;
    }
    const Sps& sps = *mSps[pps.std.seq_parameter_set_id];
    const StdVideoH264SequenceParameterSet& s = sps.std;

    if (s.flags.separate_colour_plane_flag) {
        br.u(2);
    }
    h->frameNum = br.u(s.log2_max_frame_num_minus4 + 4);
    if (!s.flags.frame_mbs_only_flag) {
        h->fieldPic = br.flag();
        if (h->fieldPic) {
            br.flag();
        }
    }
    if (h->idr) {
        h->idrPicId = br.ue();
    }
    if (s.pic_order_cnt_type == STD_VIDEO_H264_POC_TYPE_0) {
        h->pocLsb = br.u(s.log2_max_pic_order_cnt_lsb_minus4 + 4);
        if (pps.std.flags.bottom_field_pic_order_in_frame_present_flag && !h->fieldPic) {
            h->deltaPocBottom = br.se();
        }
    }
    if (s.pic_order_cnt_type == STD_VIDEO_H264_POC_TYPE_1 &&
        !s.flags.delta_pic_order_always_zero_flag) {
        h->deltaPoc[0] = br.se();
        if (pps.std.flags.bottom_field_pic_order_in_frame_present_flag && !h->fieldPic) {
            h->deltaPoc[1] = br.se();
        }
    }
    if (pps.std.flags.redundant_pic_cnt_present_flag) {
        br.ue();
    }
    if (h->sliceType == kSliceB) {
        br.flag();
    }
    uint32_t numRefL0 = pps.std.num_ref_idx_l0_default_active_minus1 + 1u;
    uint32_t numRefL1 = pps.std.num_ref_idx_l1_default_active_minus1 + 1u;
    if (h->sliceType == kSliceP || h->sliceType == kSliceSp || h->sliceType == kSliceB) {
        if (br.flag()) {
            numRefL0 = br.ue() + 1;
            if (h->sliceType == kSliceB) {
                numRefL1 = br.ue() + 1;
            }
        }
    }
    if (numRefL0 > 32 || numRefL1 > 32) {
        return false;
    }
    // ref_pic_list_modification()
    auto skipModification = [&br]() {
        if (!br.flag()) {
            return;
        }
        for (unsigned guard = 0; guard < 64 && !br.overrun(); ++guard) {
            uint32_t idc = br.ue();
            if (idc == 3) {
                return;
            }
            br.ue();
        }
    };
    if (h->sliceType != kSliceI && h->sliceType != kSliceSi) {
        skipModification();
        if (h->sliceType == kSliceB) {
            skipModification();
        }
    }
    // pred_weight_table()
    bool weighted =
            (pps.std.flags.weighted_pred_flag &&
             (h->sliceType == kSliceP || h->sliceType == kSliceSp)) ||
            (pps.std.weighted_bipred_idc == STD_VIDEO_H264_WEIGHTED_BIPRED_IDC_EXPLICIT &&
             h->sliceType == kSliceB);
    if (weighted) {
        uint32_t chromaArrayType = s.flags.separate_colour_plane_flag ? 0 : s.chroma_format_idc;
        br.ue();
        if (chromaArrayType != 0) {
            br.ue();
        }
        for (unsigned list = 0; list < (h->sliceType == kSliceB ? 2u : 1u); ++list) {
            uint32_t count = list == 0 ? numRefL0 : numRefL1;
            for (uint32_t i = 0; i < count; ++i) {
                if (br.flag()) {
                    br.se();
                    br.se();
                }
                if (chromaArrayType != 0 && br.flag()) {
                    for (int j = 0; j < 4; ++j) {
                        br.se();
                    }
                }
            }
        }
    }
    // dec_ref_pic_marking()
    if (h->nalRefIdc != 0) {
        if (h->idr) {
            h->noOutputOfPriorPics = br.flag();
            h->longTermReference = br.flag();
        } else {
            h->adaptiveMarking = br.flag();
            if (h->adaptiveMarking) {
                for (unsigned guard = 0; guard < 66 && !br.overrun(); ++guard) {
                    MemoryOp op;
                    op.op = br.ue();
                    if (op.op == 0) {
                        break;
                    }
                    if (op.op == 1 || op.op == 3) {
                        op.differenceOfPicNums = br.ue();
                    }
                    if (op.op == 2) {
                        op.longTermPicNum = br.ue();
                    }
                    if (op.op == 3 || op.op == 6) {
                        op.longTermFrameIdx = br.ue();
                    }
                    if (op.op == 4) {
                        op.maxLongTermFrameIdxPlus1 = br.ue();
                    }
                    h->memoryOps.push_back(op);
                }
            }
        }
    }
    return !br.overrun();
}

bool H264Codec::decode(const uint8_t* data, size_t size, uint64_t frameIndex, bool config,
                       CodecSink& sink) {
    for (const NalUnit& nal : splitAnnexB(data, size)) {
        if (nal.size < 2) {
            continue;
        }
        uint32_t type = nal.data[0] & 0x1f;
        if (type == kNalSps) {
            if (!parseSps(nal.data, nal.size)) {
                ALOGW("Ignoring an unreadable SPS");
            }
            continue;
        }
        if (type == kNalPps) {
            if (!parsePps(nal.data, nal.size)) {
                ALOGW("Ignoring an unreadable PPS");
            }
            continue;
        }
        if (config || (type != kNalSlice && type != kNalIdr)) {
            continue;
        }
        SliceHeader header;
        if (!parseSliceHeader(nal.data, nal.size, type, &header)) {
            ALOGW("Dropping a slice with an unreadable header");
            continue;
        }
        if (mPending && header.firstMb == 0) {
            if (!finishPicture(frameIndex, sink)) {
                return false;
            }
        }
        if (!mPending) {
            mPending = std::make_unique<PendingPicture>();
            mPending->header = header;
        }
        mPending->sliceOffsets.push_back(static_cast<uint32_t>(mPending->bitstream.size()));
        static const uint8_t kStartCode[3] = { 0, 0, 1 };
        mPending->bitstream.insert(mPending->bitstream.end(), kStartCode, kStartCode + 3);
        mPending->bitstream.insert(mPending->bitstream.end(), nal.data, nal.data + nal.size);
        if (header.sliceType != kSliceI && header.sliceType != kSliceSi) {
            mPending->intra = false;
        }
    }
    if (mPending) {
        return finishPicture(frameIndex, sink);
    }
    return true;
}

bool H264Codec::updateFormat(const Sps& sps, CodecSink& sink) {
    const StdVideoH264SequenceParameterSet& s = sps.std;
    StreamFormat format;
    format.operation = VK_VIDEO_CODEC_OPERATION_DECODE_H264_BIT_KHR;
    format.profileIdc = s.profile_idc;
    mProfile.stdProfileIdc = s.profile_idc;
    // Constrained Baseline streams decode with the Main profile's tools.
    if (s.profile_idc == STD_VIDEO_H264_PROFILE_IDC_BASELINE) {
        mProfile.stdProfileIdc = STD_VIDEO_H264_PROFILE_IDC_MAIN;
    }
    format.profileInfo = &mProfile;
    format.bitDepth = 8;
    const uint32_t widthMbs = s.pic_width_in_mbs_minus1 + 1;
    const uint32_t heightMbs =
            (s.pic_height_in_map_units_minus1 + 1) * (s.flags.frame_mbs_only_flag ? 1 : 2);
    format.codedWidth = widthMbs * 16;
    format.codedHeight = heightMbs * 16;
    const uint32_t cropUnitX = 2;
    const uint32_t cropUnitY = 2 * (s.flags.frame_mbs_only_flag ? 1 : 2);
    format.cropLeft = s.frame_crop_left_offset * cropUnitX;
    format.cropTop = s.frame_crop_top_offset * cropUnitY;
    uint32_t cropX = (s.frame_crop_left_offset + s.frame_crop_right_offset) * cropUnitX;
    uint32_t cropY = (s.frame_crop_top_offset + s.frame_crop_bottom_offset) * cropUnitY;
    if (cropX >= format.codedWidth || cropY >= format.codedHeight) {
        cropX = cropY = 0;
        format.cropLeft = format.cropTop = 0;
    }
    format.displayWidth = format.codedWidth - cropX;
    format.displayHeight = format.codedHeight - cropY;

    uint32_t level = 0;
    switch (s.level_idc) {
        case STD_VIDEO_H264_LEVEL_IDC_1_0: level = 10; break;
        case STD_VIDEO_H264_LEVEL_IDC_1_1: level = 11; break;
        case STD_VIDEO_H264_LEVEL_IDC_1_2: level = 12; break;
        case STD_VIDEO_H264_LEVEL_IDC_1_3: level = 13; break;
        case STD_VIDEO_H264_LEVEL_IDC_2_0: level = 20; break;
        case STD_VIDEO_H264_LEVEL_IDC_2_1: level = 21; break;
        case STD_VIDEO_H264_LEVEL_IDC_2_2: level = 22; break;
        case STD_VIDEO_H264_LEVEL_IDC_3_0: level = 30; break;
        case STD_VIDEO_H264_LEVEL_IDC_3_1: level = 31; break;
        case STD_VIDEO_H264_LEVEL_IDC_3_2: level = 32; break;
        case STD_VIDEO_H264_LEVEL_IDC_4_0: level = 40; break;
        case STD_VIDEO_H264_LEVEL_IDC_4_1: level = 41; break;
        case STD_VIDEO_H264_LEVEL_IDC_4_2: level = 42; break;
        case STD_VIDEO_H264_LEVEL_IDC_5_0: level = 50; break;
        case STD_VIDEO_H264_LEVEL_IDC_5_1: level = 51; break;
        case STD_VIDEO_H264_LEVEL_IDC_5_2: level = 52; break;
        default: level = 60; break;
    }
    uint32_t capacity = std::min(maxDpbMbs(level) / (widthMbs * heightMbs), 16u);
    if (sps.vuiBitstreamRestriction) {
        capacity = std::max<uint32_t>(sps.maxDecFrameBuffering, 1u);
    }
    capacity = std::min(std::max<uint32_t>(capacity, s.max_num_ref_frames), 16u);
    mDpbCapacity = std::max(capacity, 1u);
    if (s.pic_order_cnt_type == STD_VIDEO_H264_POC_TYPE_2) {
        mReorderDepth = 0;
    } else if (sps.vuiBitstreamRestriction) {
        mReorderDepth = std::min(sps.maxNumReorderFrames, mDpbCapacity);
    } else if (s.profile_idc == STD_VIDEO_H264_PROFILE_IDC_BASELINE ||
               (s.flags.constraint_set3_flag &&
                (s.profile_idc == 44 || s.profile_idc == 86 || s.profile_idc == 100 ||
                 s.profile_idc == 110 || s.profile_idc == 122 || s.profile_idc == 244))) {
        // Baseline has no B slices; intra profiles have no reordering.
        mReorderDepth = 0;
    } else {
        mReorderDepth = mDpbCapacity;
    }

    const uint32_t refs = std::max<uint32_t>(s.max_num_ref_frames, 1);
    format.dpbSlots = refs + 1;
    format.maxActiveReferences = refs;
    format.reorderDepth = mReorderDepth;
    format.colorAspects = isoColorAspects(sps.colourDescription, sps.primaries, sps.transfer,
                                          sps.matrix, sps.fullRange);

    if (format.sessionEquals(mFormat) && format.cropLeft == mFormat.cropLeft &&
        format.cropTop == mFormat.cropTop && format.displayWidth == mFormat.displayWidth &&
        format.displayHeight == mFormat.displayHeight) {
        return true;
    }
    if (!sink.setFormat(format)) {
        mFormat = StreamFormat();
        return false;
    }
    mFormat = format;
    mParametersDirty = true;
    return true;
}

bool H264Codec::updateParameters(CodecSink& sink) {
    if (!mParametersDirty) {
        return true;
    }
    std::vector<StdVideoH264SequenceParameterSet> spss;
    std::vector<StdVideoH264PictureParameterSet> ppss;
    for (const auto& sps : mSps) {
        if (sps) {
            spss.push_back(sps->std);
        }
    }
    for (const auto& pps : mPps) {
        if (pps && mSps[pps->std.seq_parameter_set_id]) {
            ppss.push_back(pps->std);
        }
    }
    VkVideoDecodeH264SessionParametersAddInfoKHR add{};
    add.sType = VK_STRUCTURE_TYPE_VIDEO_DECODE_H264_SESSION_PARAMETERS_ADD_INFO_KHR;
    add.stdSPSCount = static_cast<uint32_t>(spss.size());
    add.pStdSPSs = spss.data();
    add.stdPPSCount = static_cast<uint32_t>(ppss.size());
    add.pStdPPSs = ppss.data();
    VkVideoDecodeH264SessionParametersCreateInfoKHR info{};
    info.sType = VK_STRUCTURE_TYPE_VIDEO_DECODE_H264_SESSION_PARAMETERS_CREATE_INFO_KHR;
    info.maxStdSPSCount = static_cast<uint32_t>(mSps.size());
    info.maxStdPPSCount = static_cast<uint32_t>(mPps.size());
    info.pParametersAddInfo = &add;
    if (!sink.setParameters(&info)) {
        return false;
    }
    mParametersDirty = false;
    return true;
}

void H264Codec::computePoc(const Sps& sps, const SliceHeader& h, int32_t* top,
                           int32_t* bottom) {
    const StdVideoH264SequenceParameterSet& s = sps.std;
    const int32_t maxFrameNum = 1 << (s.log2_max_frame_num_minus4 + 4);
    if (s.pic_order_cnt_type == STD_VIDEO_H264_POC_TYPE_0) {
        int32_t prevMsb = 0;
        int32_t prevLsb = 0;
        if (!h.idr) {
            if (mPrevRefHadMmco5) {
                prevMsb = 0;
                prevLsb = mPrevRefTopPoc;
            } else {
                prevMsb = mPrevPocMsb;
                prevLsb = mPrevPocLsb;
            }
        }
        const int32_t maxLsb = 1 << (s.log2_max_pic_order_cnt_lsb_minus4 + 4);
        const int32_t lsb = static_cast<int32_t>(h.pocLsb);
        int32_t msb;
        if (lsb < prevLsb && (prevLsb - lsb) >= maxLsb / 2) {
            msb = prevMsb + maxLsb;
        } else if (lsb > prevLsb && (lsb - prevLsb) > maxLsb / 2) {
            msb = prevMsb - maxLsb;
        } else {
            msb = prevMsb;
        }
        *top = msb + lsb;
        *bottom = *top + h.deltaPocBottom;
        if (h.nalRefIdc != 0) {
            mPrevPocMsb = msb;
            mPrevPocLsb = lsb;
        }
        return;
    }

    int32_t frameNumOffset;
    int32_t prevFrameNumOffset = mPrevHadMmco5 ? 0 : mPrevFrameNumOffset;
    if (h.idr) {
        frameNumOffset = 0;
    } else if (mPrevFrameNum > h.frameNum) {
        frameNumOffset = prevFrameNumOffset + maxFrameNum;
    } else {
        frameNumOffset = prevFrameNumOffset;
    }
    mPrevFrameNumOffset = frameNumOffset;

    if (s.pic_order_cnt_type == STD_VIDEO_H264_POC_TYPE_1) {
        const int32_t cycle = s.num_ref_frames_in_pic_order_cnt_cycle;
        int32_t absFrameNum = cycle != 0 ? frameNumOffset + static_cast<int32_t>(h.frameNum) : 0;
        if (h.nalRefIdc == 0 && absFrameNum > 0) {
            --absFrameNum;
        }
        int32_t expected = 0;
        if (absFrameNum > 0) {
            int32_t deltaPerCycle = 0;
            for (int32_t i = 0; i < cycle; ++i) {
                deltaPerCycle += sps.offsetForRefFrame[i];
            }
            int32_t cycleCount = (absFrameNum - 1) / cycle;
            int32_t inCycle = (absFrameNum - 1) % cycle;
            expected = cycleCount * deltaPerCycle;
            for (int32_t i = 0; i <= inCycle; ++i) {
                expected += sps.offsetForRefFrame[i];
            }
        }
        if (h.nalRefIdc == 0) {
            expected += s.offset_for_non_ref_pic;
        }
        *top = expected + h.deltaPoc[0];
        *bottom = *top + s.offset_for_top_to_bottom_field + h.deltaPoc[1];
        return;
    }

    int32_t temp;
    if (h.idr) {
        temp = 0;
    } else if (h.nalRefIdc == 0) {
        temp = 2 * (frameNumOffset + static_cast<int32_t>(h.frameNum)) - 1;
    } else {
        temp = 2 * (frameNumOffset + static_cast<int32_t>(h.frameNum));
    }
    *top = *bottom = temp;
}

void H264Codec::unmarkReference(Picture& pic) {
    pic.shortTerm = false;
    pic.longTerm = false;
    pic.slot = -1;
}

void H264Codec::markReferences(const Sps& sps, const SliceHeader& h, Picture& current) {
    const int32_t maxFrameNum = 1 << (sps.std.log2_max_frame_num_minus4 + 4);
    for (Picture& pic : mDpb) {
        if (pic.shortTerm) {
            pic.frameNumWrap = static_cast<int32_t>(pic.frameNum) > static_cast<int32_t>(h.frameNum)
                                       ? static_cast<int32_t>(pic.frameNum) - maxFrameNum
                                       : static_cast<int32_t>(pic.frameNum);
        }
    }

    current.shortTerm = true;
    if (h.idr) {
        for (Picture& pic : mDpb) {
            unmarkReference(pic);
        }
        if (h.longTermReference) {
            current.shortTerm = false;
            current.longTerm = true;
            current.longTermFrameIdx = 0;
            mMaxLongTermFrameIdx = 0;
        } else {
            mMaxLongTermFrameIdx = -1;
        }
        return;
    }

    const uint32_t maxRefs = std::max<uint32_t>(sps.std.max_num_ref_frames, 1);
    if (!h.adaptiveMarking) {
        uint32_t refs = 0;
        for (const Picture& pic : mDpb) {
            refs += (pic.shortTerm || pic.longTerm) ? 1 : 0;
        }
        while (refs >= maxRefs) {
            Picture* oldest = nullptr;
            for (Picture& pic : mDpb) {
                if (pic.shortTerm && (!oldest || pic.frameNumWrap < oldest->frameNumWrap)) {
                    oldest = &pic;
                }
            }
            if (!oldest) {
                break;
            }
            unmarkReference(*oldest);
            --refs;
        }
        return;
    }

    const int32_t currPicNum = static_cast<int32_t>(h.frameNum);
    for (const MemoryOp& op : h.memoryOps) {
        switch (op.op) {
            case 1: {
                int32_t picNumX = currPicNum - static_cast<int32_t>(op.differenceOfPicNums + 1);
                for (Picture& pic : mDpb) {
                    if (pic.shortTerm && pic.frameNumWrap == picNumX) {
                        unmarkReference(pic);
                    }
                }
                break;
            }
            case 2:
                for (Picture& pic : mDpb) {
                    if (pic.longTerm && pic.longTermFrameIdx == op.longTermPicNum) {
                        unmarkReference(pic);
                    }
                }
                break;
            case 3: {
                int32_t picNumX = currPicNum - static_cast<int32_t>(op.differenceOfPicNums + 1);
                for (Picture& pic : mDpb) {
                    if (pic.longTerm && pic.longTermFrameIdx == op.longTermFrameIdx) {
                        unmarkReference(pic);
                    }
                }
                for (Picture& pic : mDpb) {
                    if (pic.shortTerm && pic.frameNumWrap == picNumX) {
                        pic.shortTerm = false;
                        pic.longTerm = true;
                        pic.longTermFrameIdx = op.longTermFrameIdx;
                    }
                }
                break;
            }
            case 4:
                mMaxLongTermFrameIdx = static_cast<int32_t>(op.maxLongTermFrameIdxPlus1) - 1;
                for (Picture& pic : mDpb) {
                    if (pic.longTerm &&
                        static_cast<int32_t>(pic.longTermFrameIdx) > mMaxLongTermFrameIdx) {
                        unmarkReference(pic);
                    }
                }
                break;
            case 5:
                for (Picture& pic : mDpb) {
                    unmarkReference(pic);
                }
                mMaxLongTermFrameIdx = -1;
                break;
            case 6:
                for (Picture& pic : mDpb) {
                    if (pic.longTerm && pic.longTermFrameIdx == op.longTermFrameIdx) {
                        unmarkReference(pic);
                    }
                }
                current.shortTerm = false;
                current.longTerm = true;
                current.longTermFrameIdx = op.longTermFrameIdx;
                break;
            default:
                break;
        }
    }
    // A stream that keeps too many references loses its oldest short-term one.
    uint32_t refs = 1;
    for (const Picture& pic : mDpb) {
        refs += (pic.shortTerm || pic.longTerm) ? 1 : 0;
    }
    while (refs > maxRefs) {
        Picture* oldest = nullptr;
        for (Picture& pic : mDpb) {
            if (pic.shortTerm && (!oldest || pic.frameNumWrap < oldest->frameNumWrap)) {
                oldest = &pic;
            }
        }
        if (!oldest) {
            break;
        }
        unmarkReference(*oldest);
        --refs;
    }
}

void H264Codec::removeUnused(CodecSink& sink) {
    (void)sink;
    mDpb.erase(std::remove_if(mDpb.begin(), mDpb.end(),
                              [](const Picture& pic) {
                                  return !pic.shortTerm && !pic.longTerm && !pic.waitingOutput;
                              }),
               mDpb.end());
}

void H264Codec::bump(CodecSink& sink, uint32_t maxWaiting) {
    while (true) {
        uint32_t waiting = 0;
        uint32_t used = 0;
        Picture* first = nullptr;
        for (Picture& pic : mDpb) {
            if (pic.waitingOutput) {
                ++waiting;
                if (!first || pic.poc < first->poc) {
                    first = &pic;
                }
            }
            if (pic.waitingOutput || pic.shortTerm || pic.longTerm) {
                ++used;
            }
        }
        if (!first || (waiting <= maxWaiting && used <= mDpbCapacity)) {
            break;
        }
        first->waitingOutput = false;
        sink.output(first->id, first->frameIndex);
        removeUnused(sink);
    }
}

void H264Codec::outputAll(CodecSink& sink) {
    while (true) {
        Picture* first = nullptr;
        for (Picture& pic : mDpb) {
            if (pic.waitingOutput && (!first || pic.poc < first->poc)) {
                first = &pic;
            }
        }
        if (!first) {
            break;
        }
        first->waitingOutput = false;
        sink.output(first->id, first->frameIndex);
    }
    removeUnused(sink);
}

void H264Codec::discardAll(CodecSink& sink) {
    for (Picture& pic : mDpb) {
        if (pic.waitingOutput) {
            pic.waitingOutput = false;
            sink.discard(pic.id, pic.frameIndex);
        }
    }
    removeUnused(sink);
}

int32_t H264Codec::freeSlot() const {
    for (uint32_t slot = 0; slot < mFormat.dpbSlots; ++slot) {
        bool used = false;
        for (const Picture& pic : mDpb) {
            if (pic.slot == static_cast<int32_t>(slot)) {
                used = true;
                break;
            }
        }
        if (!used) {
            return static_cast<int32_t>(slot);
        }
    }
    return -1;
}

bool H264Codec::finishPicture(uint64_t frameIndex, CodecSink& sink) {
    std::unique_ptr<PendingPicture> pending = std::move(mPending);
    const SliceHeader& h = pending->header;
    const Pps& pps = *mPps[h.ppsId];
    const uint32_t spsId = pps.std.seq_parameter_set_id;
    if (!mSps[spsId]) {
        return true;
    }
    const Sps& sps = *mSps[spsId];
    if (h.fieldPic) {
        ALOGW("Field pictures are not decoded; dropping one");
        return true;
    }
    if (sps.std.chroma_format_idc != STD_VIDEO_H264_CHROMA_FORMAT_IDC_420 ||
        sps.std.bit_depth_luma_minus8 != 0 || sps.std.bit_depth_chroma_minus8 != 0) {
        ALOGE("Only 8-bit 4:2:0 H.264 decodes in hardware");
        return false;
    }
    if (!mStarted) {
        if (!h.idr && !pending->intra) {
            // A stream decodes from an IDR or intra picture onwards.
            return true;
        }
        mStarted = true;
    }

    const bool mmco5 = std::any_of(h.memoryOps.begin(), h.memoryOps.end(),
                                   [](const MemoryOp& op) { return op.op == 5; });
    if (h.idr || mmco5) {
        if (h.idr && h.noOutputOfPriorPics) {
            discardAll(sink);
        } else {
            outputAll(sink);
        }
    }
    if (h.idr || mActiveSpsId == UINT32_MAX) {
        if (h.idr) {
            for (Picture& pic : mDpb) {
                unmarkReference(pic);
            }
            removeUnused(sink);
        }
        if (!updateFormat(sps, sink)) {
            return false;
        }
        mActiveSpsId = spsId;
    }
    if (!updateParameters(sink)) {
        return false;
    }

    int32_t top = 0;
    int32_t bottom = 0;
    computePoc(sps, h, &top, &bottom);

    Picture current;
    current.frameIndex = frameIndex;
    current.frameNum = h.frameNum;
    current.topPoc = top;
    current.bottomPoc = bottom;
    current.poc = std::min(top, bottom);
    current.waitingOutput = true;

    // Every picture reconstructs into a slot: without one RADV decodes into
    // slot 0 of the output image, beside a reference that may sit in slot 0.
    // A picture no later picture references gives its slot back at once.
    {
        current.slot = freeSlot();
        if (current.slot < 0) {
            // A broken stream kept more references than it declared.
            Picture* oldest = nullptr;
            for (Picture& pic : mDpb) {
                if (pic.slot >= 0 && pic.shortTerm &&
                    (!oldest || pic.frameNumWrap < oldest->frameNumWrap)) {
                    oldest = &pic;
                }
            }
            if (!oldest) {
                ALOGE("No free reference slot");
                return false;
            }
            unmarkReference(*oldest);
            removeUnused(sink);
            current.slot = freeSlot();
        }
    }

    StdVideoDecodeH264PictureInfo std{};
    std.flags.is_intra = pending->intra;
    std.flags.IdrPicFlag = h.idr;
    std.flags.is_reference = h.nalRefIdc != 0;
    std.seq_parameter_set_id = static_cast<uint8_t>(spsId);
    std.pic_parameter_set_id = static_cast<uint8_t>(h.ppsId);
    std.frame_num = static_cast<uint16_t>(h.frameNum);
    std.idr_pic_id = static_cast<uint16_t>(h.idrPicId);
    std.PicOrderCnt[0] = top;
    std.PicOrderCnt[1] = bottom;

    VkVideoDecodeH264PictureInfoKHR info{};
    info.sType = VK_STRUCTURE_TYPE_VIDEO_DECODE_H264_PICTURE_INFO_KHR;
    info.pStdPictureInfo = &std;
    info.sliceCount = static_cast<uint32_t>(pending->sliceOffsets.size());
    info.pSliceOffsets = pending->sliceOffsets.data();

    DecodeRequest request;
    request.pictureInfo = &info;
    request.bitstream = pending->bitstream.data();
    request.bitstreamSize = pending->bitstream.size();
    for (Picture& pic : mDpb) {
        if (pic.slot < 0 || (!pic.shortTerm && !pic.longTerm)) {
            continue;
        }
        pic.refInfo = {};
        pic.refInfo.flags.used_for_long_term_reference = pic.longTerm;
        pic.refInfo.FrameNum = static_cast<uint16_t>(pic.longTerm ? pic.longTermFrameIdx
                                                                  : pic.frameNum);
        pic.refInfo.PicOrderCnt[0] = pic.topPoc;
        pic.refInfo.PicOrderCnt[1] = pic.bottomPoc;
        pic.slotInfo.sType = VK_STRUCTURE_TYPE_VIDEO_DECODE_H264_DPB_SLOT_INFO_KHR;
        pic.slotInfo.pNext = nullptr;
        pic.slotInfo.pStdReferenceInfo = &pic.refInfo;
        request.references.push_back({ pic.slot, &pic.slotInfo });
    }

    // Reference marking happens after decoding; the reference info of the
    // current picture describes it as it will be referenced.
    if (h.nalRefIdc != 0) {
        markReferences(sps, h, current);
    }
    if (mmco5) {
        // After memory_management_control_operation 5 the picture counts as
        // frame_num 0 with its order counts relative to itself.
        int32_t temp = std::min(top, bottom);
        current.topPoc -= temp;
        current.bottomPoc -= temp;
        current.poc = std::min(current.topPoc, current.bottomPoc);
        current.frameNum = 0;
    }
    StdVideoDecodeH264ReferenceInfo setupRef{};
    VkVideoDecodeH264DpbSlotInfoKHR setupInfo{};
    if (current.slot >= 0) {
        setupRef.flags.used_for_long_term_reference = current.longTerm;
        setupRef.FrameNum = static_cast<uint16_t>(current.longTerm ? current.longTermFrameIdx
                                                                   : h.frameNum);
        setupRef.PicOrderCnt[0] = top;
        setupRef.PicOrderCnt[1] = bottom;
        setupInfo.sType = VK_STRUCTURE_TYPE_VIDEO_DECODE_H264_DPB_SLOT_INFO_KHR;
        setupInfo.pStdReferenceInfo = &setupRef;
        request.setupSlot = current.slot;
        request.setupSlotInfo = &setupInfo;
    }

    current.id = sink.decode(request);
    if (current.id == kNoPicture) {
        return false;
    }
    if (h.nalRefIdc == 0) {
        current.shortTerm = false;
        current.longTerm = false;
        current.slot = -1;
    }

    // Order count state for the next picture.
    mPrevHadMmco5 = mmco5;
    mPrevFrameNum = mmco5 ? 0 : h.frameNum;
    if (h.nalRefIdc != 0) {
        mPrevRefHadMmco5 = mmco5;
        mPrevRefTopPoc = current.topPoc;
        if (mmco5) {
            mPrevPocMsb = 0;
            mPrevPocLsb = current.topPoc;
        }
    }

    removeUnused(sink);
    mDpb.push_back(current);
    bump(sink, mReorderDepth);
    return true;
}

void H264Codec::drain(CodecSink& sink) {
    if (mPending) {
        mPending.reset();
    }
    outputAll(sink);
}

void H264Codec::flush() {
    mPending.reset();
    mDpb.clear();
    mStarted = false;
    mPrevPocMsb = 0;
    mPrevPocLsb = 0;
    mPrevFrameNum = 0;
    mPrevFrameNumOffset = 0;
    mPrevHadMmco5 = false;
    mPrevRefHadMmco5 = false;
    mPrevRefTopPoc = 0;
    mMaxLongTermFrameIdx = -1;
}

bool H264Codec::holdsFrame(uint64_t frameIndex) const {
    return std::any_of(mDpb.begin(), mDpb.end(), [frameIndex](const Picture& pic) {
        return pic.waitingOutput && pic.frameIndex == frameIndex;
    });
}

}  // namespace droidloom::vkc2
