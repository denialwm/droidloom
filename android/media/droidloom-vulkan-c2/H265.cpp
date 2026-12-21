/*
 * Copyright 2026 Denial OS / Droidloom Contributors
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 */

#define LOG_TAG "DroidloomVkH265"

#include "H265.h"

#include <algorithm>
#include <cstring>

#include <log/log.h>

#include "ColorAspects.h"

namespace droidloom::vkc2 {

namespace {

constexpr uint32_t kNalRaslN = 8;
constexpr uint32_t kNalRaslR = 9;
constexpr uint32_t kNalBlaWLp = 16;
constexpr uint32_t kNalIdrWRadl = 19;
constexpr uint32_t kNalIdrNLp = 20;
constexpr uint32_t kNalCra = 21;
constexpr uint32_t kNalVps = 32;
constexpr uint32_t kNalSps = 33;
constexpr uint32_t kNalPps = 34;
constexpr uint32_t kNalEos = 36;
constexpr uint32_t kNalEob = 37;

bool isIrap(uint32_t type) {
    return type >= kNalBlaWLp && type <= 23;
}
bool isIdr(uint32_t type) {
    return type == kNalIdrWRadl || type == kNalIdrNLp;
}
bool isRasl(uint32_t type) {
    return type == kNalRaslN || type == kNalRaslR;
}
bool isRadl(uint32_t type) {
    return type == 6 || type == 7;
}
// Sub-layer non-reference picture.
bool isSlnr(uint32_t type) {
    return type <= 14 && (type % 2) == 0;
}
bool isVcl(uint32_t type) {
    return type <= kNalCra && (type <= 9 || type >= kNalBlaWLp);
}

uint32_t ceilLog2(uint32_t v) {
    uint32_t bits = 0;
    while ((1u << bits) < v) {
        ++bits;
    }
    return bits;
}

// Table 7-6 default scaling lists for 8x8 and larger, in diagonal scan order.
constexpr uint8_t kDefaultIntra[64] = {
    16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 17, 16, 17, 16, 17, 18,
    17, 18, 18, 17, 18, 21, 19, 20, 21, 20, 19, 21, 24, 22, 22, 24,
    24, 22, 22, 24, 25, 25, 27, 30, 27, 25, 25, 29, 31, 35, 35, 31,
    29, 36, 41, 44, 41, 36, 47, 54, 54, 47, 65, 70, 65, 88, 88, 115,
};
constexpr uint8_t kDefaultInter[64] = {
    16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 17, 17, 17, 17, 17, 18,
    18, 18, 18, 18, 18, 20, 20, 20, 20, 20, 20, 20, 24, 24, 24, 24,
    24, 24, 24, 24, 25, 25, 25, 25, 25, 25, 25, 28, 28, 28, 28, 28,
    28, 33, 33, 33, 33, 33, 41, 41, 41, 41, 54, 54, 54, 71, 71, 91,
};

uint8_t* scalingList(StdVideoH265ScalingLists* lists, uint32_t sizeId, uint32_t matrixId) {
    switch (sizeId) {
        case 0: return lists->ScalingList4x4[matrixId];
        case 1: return lists->ScalingList8x8[matrixId];
        case 2: return lists->ScalingList16x16[matrixId];
        default: return lists->ScalingList32x32[matrixId / 3];
    }
}

void defaultScalingList(StdVideoH265ScalingLists* lists, uint32_t sizeId, uint32_t matrixId) {
    uint8_t* list = scalingList(lists, sizeId, matrixId);
    if (sizeId == 0) {
        std::memset(list, 16, 16);
    } else {
        std::memcpy(list, matrixId < 3 ? kDefaultIntra : kDefaultInter, 64);
    }
    if (sizeId == 2) {
        lists->ScalingListDCCoef16x16[matrixId] = 16;
    } else if (sizeId == 3) {
        lists->ScalingListDCCoef32x32[matrixId / 3] = 16;
    }
}

// scaling_list_data() (7.3.4), lists in coded (diagonal scan) order.
void parseScalingLists(BitReader& br, StdVideoH265ScalingLists* lists) {
    for (uint32_t sizeId = 0; sizeId < 4; ++sizeId) {
        const uint32_t step = sizeId == 3 ? 3 : 1;
        const uint32_t count = std::min(64u, 1u << (4 + (sizeId << 1)));
        for (uint32_t matrixId = 0; matrixId < 6; matrixId += step) {
            uint8_t* list = scalingList(lists, sizeId, matrixId);
            if (!br.flag()) {
                const uint32_t delta = br.ue();
                if (delta == 0 || delta * step > matrixId) {
                    defaultScalingList(lists, sizeId, matrixId);
                    continue;
                }
                const uint32_t ref = matrixId - delta * step;
                std::memcpy(list, scalingList(lists, sizeId, ref), count);
                if (sizeId == 2) {
                    lists->ScalingListDCCoef16x16[matrixId] = lists->ScalingListDCCoef16x16[ref];
                } else if (sizeId == 3) {
                    lists->ScalingListDCCoef32x32[matrixId / 3] =
                            lists->ScalingListDCCoef32x32[ref / 3];
                }
                continue;
            }
            int32_t next = 8;
            if (sizeId > 1) {
                next = br.se() + 8;
                if (sizeId == 2) {
                    lists->ScalingListDCCoef16x16[matrixId] = static_cast<uint8_t>(next);
                } else {
                    lists->ScalingListDCCoef32x32[matrixId / 3] = static_cast<uint8_t>(next);
                }
            }
            for (uint32_t i = 0; i < count; ++i) {
                next = (next + br.se() + 256) % 256;
                list[i] = static_cast<uint8_t>(next);
            }
        }
    }
}

void parseProfileTierLevel(BitReader& br, uint32_t maxSubLayersMinus1,
                           StdVideoH265ProfileTierLevel* ptl, uint32_t* compatibility) {
    br.u(2);
    ptl->flags.general_tier_flag = br.flag();
    ptl->general_profile_idc = static_cast<StdVideoH265ProfileIdc>(br.u(5));
    *compatibility = br.u(32);
    ptl->flags.general_progressive_source_flag = br.flag();
    ptl->flags.general_interlaced_source_flag = br.flag();
    ptl->flags.general_non_packed_constraint_flag = br.flag();
    ptl->flags.general_frame_only_constraint_flag = br.flag();
    br.skip(44);
    const uint32_t level = br.u(8);
    StdVideoH265LevelIdc idc;
    switch (level) {
        case 30: idc = STD_VIDEO_H265_LEVEL_IDC_1_0; break;
        case 60: idc = STD_VIDEO_H265_LEVEL_IDC_2_0; break;
        case 63: idc = STD_VIDEO_H265_LEVEL_IDC_2_1; break;
        case 90: idc = STD_VIDEO_H265_LEVEL_IDC_3_0; break;
        case 93: idc = STD_VIDEO_H265_LEVEL_IDC_3_1; break;
        case 120: idc = STD_VIDEO_H265_LEVEL_IDC_4_0; break;
        case 123: idc = STD_VIDEO_H265_LEVEL_IDC_4_1; break;
        case 150: idc = STD_VIDEO_H265_LEVEL_IDC_5_0; break;
        case 153: idc = STD_VIDEO_H265_LEVEL_IDC_5_1; break;
        case 156: idc = STD_VIDEO_H265_LEVEL_IDC_5_2; break;
        case 180: idc = STD_VIDEO_H265_LEVEL_IDC_6_0; break;
        case 183: idc = STD_VIDEO_H265_LEVEL_IDC_6_1; break;
        default: idc = STD_VIDEO_H265_LEVEL_IDC_6_2; break;
    }
    ptl->general_level_idc = idc;
    bool profilePresent[8] = {};
    bool levelPresent[8] = {};
    for (uint32_t i = 0; i < maxSubLayersMinus1; ++i) {
        profilePresent[i] = br.flag();
        levelPresent[i] = br.flag();
    }
    if (maxSubLayersMinus1 > 0) {
        for (uint32_t i = maxSubLayersMinus1; i < 8; ++i) {
            br.u(2);
        }
    }
    for (uint32_t i = 0; i < maxSubLayersMinus1; ++i) {
        if (profilePresent[i]) {
            br.skip(88);
        }
        if (levelPresent[i]) {
            br.u(8);
        }
    }
}

void parseDecPicBufMgr(BitReader& br, uint32_t maxSubLayersMinus1, bool orderingInfoPresent,
                       StdVideoH265DecPicBufMgr* mgr) {
    for (uint32_t i = orderingInfoPresent ? 0 : maxSubLayersMinus1; i <= maxSubLayersMinus1;
         ++i) {
        mgr->max_dec_pic_buffering_minus1[i] = static_cast<uint8_t>(std::min(br.ue(), 15u));
        mgr->max_num_reorder_pics[i] = static_cast<uint8_t>(std::min(br.ue(), 15u));
        mgr->max_latency_increase_plus1[i] = br.ue();
    }
    if (!orderingInfoPresent) {
        for (uint32_t i = 0; i < maxSubLayersMinus1; ++i) {
            mgr->max_dec_pic_buffering_minus1[i] =
                    mgr->max_dec_pic_buffering_minus1[maxSubLayersMinus1];
            mgr->max_num_reorder_pics[i] = mgr->max_num_reorder_pics[maxSubLayersMinus1];
            mgr->max_latency_increase_plus1[i] =
                    mgr->max_latency_increase_plus1[maxSubLayersMinus1];
        }
    }
}

void skipSubLayerHrd(BitReader& br, uint32_t cpbCount, bool subPic) {
    for (uint32_t i = 0; i < cpbCount && !br.overrun(); ++i) {
        br.ue();
        br.ue();
        if (subPic) {
            br.ue();
            br.ue();
        }
        br.flag();
    }
}

void skipHrd(BitReader& br, bool commonInfo, uint32_t maxSubLayersMinus1) {
    bool nal = false;
    bool vcl = false;
    bool subPic = false;
    if (commonInfo) {
        nal = br.flag();
        vcl = br.flag();
        if (nal || vcl) {
            subPic = br.flag();
            if (subPic) {
                br.u(8);
                br.u(5);
                br.flag();
                br.u(5);
            }
            br.u(4);
            br.u(4);
            if (subPic) {
                br.u(4);
            }
            br.u(5);
            br.u(5);
            br.u(5);
        }
    }
    for (uint32_t i = 0; i <= maxSubLayersMinus1 && !br.overrun(); ++i) {
        bool fixedGeneral = br.flag();
        bool fixedWithinCvs = true;
        if (!fixedGeneral) {
            fixedWithinCvs = br.flag();
        }
        bool lowDelay = false;
        if (fixedWithinCvs) {
            br.ue();
        } else {
            lowDelay = br.flag();
        }
        uint32_t cpbCount = 1;
        if (!lowDelay) {
            cpbCount = br.ue() + 1;
        }
        if (nal) {
            skipSubLayerHrd(br, cpbCount, subPic);
        }
        if (vcl) {
            skipSubLayerHrd(br, cpbCount, subPic);
        }
    }
}

}  // namespace

H265Codec::H265Codec() {
    mProfile.sType = VK_STRUCTURE_TYPE_VIDEO_DECODE_H265_PROFILE_INFO_KHR;
}

H265Codec::~H265Codec() = default;

bool H265Codec::parseVps(const uint8_t* data, size_t size) {
    std::vector<uint8_t> rbsp = unescapeRbsp(data + 2, size - 2);
    BitReader br(rbsp.data(), rbsp.size());
    auto vps = std::make_unique<Vps>();
    vps->raw.assign(data, data + size);
    StdVideoH265VideoParameterSet& v = vps->std;
    const uint32_t id = br.u(4);
    br.u(2);
    br.u(6);
    v.vps_video_parameter_set_id = static_cast<uint8_t>(id);
    v.vps_max_sub_layers_minus1 = static_cast<uint8_t>(std::min(br.u(3), 6u));
    v.flags.vps_temporal_id_nesting_flag = br.flag();
    br.u(16);
    uint32_t compatibility = 0;
    parseProfileTierLevel(br, v.vps_max_sub_layers_minus1, &vps->ptl, &compatibility);
    v.flags.vps_sub_layer_ordering_info_present_flag = br.flag();
    parseDecPicBufMgr(br, v.vps_max_sub_layers_minus1,
                      v.flags.vps_sub_layer_ordering_info_present_flag, &vps->dpbMgr);
    // Timing and HRD do not matter to decoding.
    v.pDecPicBufMgr = &vps->dpbMgr;
    v.pProfileTierLevel = &vps->ptl;
    if (br.overrun()) {
        return false;
    }
    auto& slot = mVps[id];
    if (!slot || slot->raw != vps->raw) {
        slot = std::move(vps);
        mParametersDirty = true;
    }
    return true;
}

bool H265Codec::parseShortTermRps(BitReader& br, const Sps& sps, uint32_t index,
                                  ShortTermRps* out, StdVideoH265ShortTermRefPicSet* s,
                                  uint32_t* refDeltas) {
    const uint32_t numSets = sps.std.num_short_term_ref_pic_sets;
    *out = ShortTermRps();
    bool inter = false;
    if (index != 0) {
        inter = br.flag();
    }
    if (s) {
        s->flags.inter_ref_pic_set_prediction_flag = inter;
    }
    if (inter) {
        uint32_t deltaIdxMinus1 = 0;
        if (index == numSets) {
            deltaIdxMinus1 = br.ue();
        }
        if (deltaIdxMinus1 + 1 > index) {
            return false;
        }
        const bool sign = br.flag();
        const uint32_t absMinus1 = br.ue();
        const ShortTermRps& ref = sps.rps[index - (deltaIdxMinus1 + 1)];
        if (refDeltas) {
            *refDeltas = ref.numDeltaPocs();
        }
        const int32_t deltaRps = (sign ? -1 : 1) * static_cast<int32_t>(absMinus1 + 1);
        bool used[33] = {};
        bool useDelta[33] = {};
        for (uint32_t j = 0; j <= ref.numDeltaPocs(); ++j) {
            used[j] = br.flag();
            useDelta[j] = used[j] ? true : br.flag();
        }
        if (s) {
            s->flags.delta_rps_sign = sign;
            s->delta_idx_minus1 = deltaIdxMinus1;
            s->abs_delta_rps_minus1 = static_cast<uint16_t>(absMinus1);
            for (uint32_t j = 0; j <= ref.numDeltaPocs() && j < 16; ++j) {
                s->used_by_curr_pic_flag |= static_cast<uint16_t>(used[j] << j);
                s->use_delta_flag |= static_cast<uint16_t>(useDelta[j] << j);
            }
        }
        // (7-61) and (7-62).
        uint32_t i = 0;
        for (int32_t j = static_cast<int32_t>(ref.numPositive) - 1; j >= 0; --j) {
            int32_t dPoc = ref.deltaPocS1[j] + deltaRps;
            if (dPoc < 0 && useDelta[ref.numNegative + j] && i < 16) {
                out->deltaPocS0[i] = dPoc;
                out->usedS0[i++] = used[ref.numNegative + j];
            }
        }
        if (deltaRps < 0 && useDelta[ref.numDeltaPocs()] && i < 16) {
            out->deltaPocS0[i] = deltaRps;
            out->usedS0[i++] = used[ref.numDeltaPocs()];
        }
        for (uint32_t j = 0; j < ref.numNegative; ++j) {
            int32_t dPoc = ref.deltaPocS0[j] + deltaRps;
            if (dPoc < 0 && useDelta[j] && i < 16) {
                out->deltaPocS0[i] = dPoc;
                out->usedS0[i++] = used[j];
            }
        }
        out->numNegative = i;
        i = 0;
        for (int32_t j = static_cast<int32_t>(ref.numNegative) - 1; j >= 0; --j) {
            int32_t dPoc = ref.deltaPocS0[j] + deltaRps;
            if (dPoc > 0 && useDelta[j] && i < 16) {
                out->deltaPocS1[i] = dPoc;
                out->usedS1[i++] = used[j];
            }
        }
        if (deltaRps > 0 && useDelta[ref.numDeltaPocs()] && i < 16) {
            out->deltaPocS1[i] = deltaRps;
            out->usedS1[i++] = used[ref.numDeltaPocs()];
        }
        for (uint32_t j = 0; j < ref.numPositive; ++j) {
            int32_t dPoc = ref.deltaPocS1[j] + deltaRps;
            if (dPoc > 0 && useDelta[ref.numNegative + j] && i < 16) {
                out->deltaPocS1[i] = dPoc;
                out->usedS1[i++] = used[ref.numNegative + j];
            }
        }
        out->numPositive = i;
    } else {
        out->numNegative = br.ue();
        out->numPositive = br.ue();
        if (out->numNegative > 16 || out->numPositive > 16 ||
            out->numNegative + out->numPositive > 16) {
            return false;
        }
        int32_t poc = 0;
        for (uint32_t i = 0; i < out->numNegative; ++i) {
            const uint32_t minus1 = br.ue();
            poc -= static_cast<int32_t>(minus1 + 1);
            out->deltaPocS0[i] = poc;
            out->usedS0[i] = br.flag();
            if (s) {
                s->delta_poc_s0_minus1[i] = static_cast<uint16_t>(minus1);
                s->used_by_curr_pic_s0_flag |= static_cast<uint16_t>(out->usedS0[i] << i);
            }
        }
        poc = 0;
        for (uint32_t i = 0; i < out->numPositive; ++i) {
            const uint32_t minus1 = br.ue();
            poc += static_cast<int32_t>(minus1 + 1);
            out->deltaPocS1[i] = poc;
            out->usedS1[i] = br.flag();
            if (s) {
                s->delta_poc_s1_minus1[i] = static_cast<uint16_t>(minus1);
                s->used_by_curr_pic_s1_flag |= static_cast<uint16_t>(out->usedS1[i] << i);
            }
        }
    }
    if (s) {
        s->num_negative_pics = static_cast<uint8_t>(out->numNegative);
        s->num_positive_pics = static_cast<uint8_t>(out->numPositive);
    }
    return !br.overrun();
}

bool H265Codec::parseSps(const uint8_t* data, size_t size) {
    std::vector<uint8_t> rbsp = unescapeRbsp(data + 2, size - 2);
    BitReader br(rbsp.data(), rbsp.size());
    auto sps = std::make_unique<Sps>();
    sps->raw.assign(data, data + size);
    StdVideoH265SequenceParameterSet& s = sps->std;

    s.sps_video_parameter_set_id = static_cast<uint8_t>(br.u(4));
    s.sps_max_sub_layers_minus1 = static_cast<uint8_t>(std::min(br.u(3), 6u));
    s.flags.sps_temporal_id_nesting_flag = br.flag();
    parseProfileTierLevel(br, s.sps_max_sub_layers_minus1, &sps->ptl,
                          &sps->profileCompatibility);
    const uint32_t id = br.ue();
    if (id >= mSps.size()) {
        return false;
    }
    s.sps_seq_parameter_set_id = static_cast<uint8_t>(id);
    s.chroma_format_idc = static_cast<StdVideoH265ChromaFormatIdc>(br.ue());
    if (s.chroma_format_idc == STD_VIDEO_H265_CHROMA_FORMAT_IDC_444) {
        s.flags.separate_colour_plane_flag = br.flag();
    }
    s.pic_width_in_luma_samples = br.ue();
    s.pic_height_in_luma_samples = br.ue();
    s.flags.conformance_window_flag = br.flag();
    if (s.flags.conformance_window_flag) {
        s.conf_win_left_offset = br.ue();
        s.conf_win_right_offset = br.ue();
        s.conf_win_top_offset = br.ue();
        s.conf_win_bottom_offset = br.ue();
    }
    s.bit_depth_luma_minus8 = static_cast<uint8_t>(br.ue());
    s.bit_depth_chroma_minus8 = static_cast<uint8_t>(br.ue());
    s.log2_max_pic_order_cnt_lsb_minus4 = static_cast<uint8_t>(br.ue());
    if (s.log2_max_pic_order_cnt_lsb_minus4 > 12) {
        return false;
    }
    s.flags.sps_sub_layer_ordering_info_present_flag = br.flag();
    parseDecPicBufMgr(br, s.sps_max_sub_layers_minus1,
                      s.flags.sps_sub_layer_ordering_info_present_flag, &sps->dpbMgr);
    s.log2_min_luma_coding_block_size_minus3 = static_cast<uint8_t>(br.ue());
    s.log2_diff_max_min_luma_coding_block_size = static_cast<uint8_t>(br.ue());
    s.log2_min_luma_transform_block_size_minus2 = static_cast<uint8_t>(br.ue());
    s.log2_diff_max_min_luma_transform_block_size = static_cast<uint8_t>(br.ue());
    s.max_transform_hierarchy_depth_inter = static_cast<uint8_t>(br.ue());
    s.max_transform_hierarchy_depth_intra = static_cast<uint8_t>(br.ue());
    s.flags.scaling_list_enabled_flag = br.flag();
    if (s.flags.scaling_list_enabled_flag) {
        s.flags.sps_scaling_list_data_present_flag = br.flag();
        if (s.flags.sps_scaling_list_data_present_flag) {
            parseScalingLists(br, &sps->scaling);
        } else {
            for (uint32_t sizeId = 0; sizeId < 4; ++sizeId) {
                for (uint32_t m = 0; m < 6; m += sizeId == 3 ? 3 : 1) {
                    defaultScalingList(&sps->scaling, sizeId, m);
                }
            }
        }
    }
    s.flags.amp_enabled_flag = br.flag();
    s.flags.sample_adaptive_offset_enabled_flag = br.flag();
    s.flags.pcm_enabled_flag = br.flag();
    if (s.flags.pcm_enabled_flag) {
        s.pcm_sample_bit_depth_luma_minus1 = static_cast<uint8_t>(br.u(4));
        s.pcm_sample_bit_depth_chroma_minus1 = static_cast<uint8_t>(br.u(4));
        s.log2_min_pcm_luma_coding_block_size_minus3 = static_cast<uint8_t>(br.ue());
        s.log2_diff_max_min_pcm_luma_coding_block_size = static_cast<uint8_t>(br.ue());
        s.flags.pcm_loop_filter_disabled_flag = br.flag();
    }
    const uint32_t numSets = br.ue();
    if (numSets > 64) {
        return false;
    }
    s.num_short_term_ref_pic_sets = static_cast<uint8_t>(numSets);
    for (uint32_t i = 0; i < numSets; ++i) {
        if (!parseShortTermRps(br, *sps, i, &sps->rps[i], &sps->stdRps[i], nullptr)) {
            return false;
        }
    }
    s.flags.long_term_ref_pics_present_flag = br.flag();
    if (s.flags.long_term_ref_pics_present_flag) {
        const uint32_t count = br.ue();
        if (count > 32) {
            return false;
        }
        s.num_long_term_ref_pics_sps = static_cast<uint8_t>(count);
        for (uint32_t i = 0; i < count; ++i) {
            sps->longTerm.lt_ref_pic_poc_lsb_sps[i] = br.u(s.log2_max_pic_order_cnt_lsb_minus4 + 4);
            sps->longTerm.used_by_curr_pic_lt_sps_flag |= static_cast<uint32_t>(br.flag()) << i;
        }
    }
    s.flags.sps_temporal_mvp_enabled_flag = br.flag();
    s.flags.strong_intra_smoothing_enabled_flag = br.flag();
    s.flags.vui_parameters_present_flag = br.flag();
    if (s.flags.vui_parameters_present_flag) {
        StdVideoH265SequenceParameterSetVui& vui = sps->vui;
        vui.flags.aspect_ratio_info_present_flag = br.flag();
        if (vui.flags.aspect_ratio_info_present_flag) {
            vui.aspect_ratio_idc = static_cast<StdVideoH265AspectRatioIdc>(br.u(8));
            if (vui.aspect_ratio_idc == STD_VIDEO_H265_ASPECT_RATIO_IDC_EXTENDED_SAR) {
                vui.sar_width = static_cast<uint16_t>(br.u(16));
                vui.sar_height = static_cast<uint16_t>(br.u(16));
            }
        }
        vui.flags.overscan_info_present_flag = br.flag();
        if (vui.flags.overscan_info_present_flag) {
            vui.flags.overscan_appropriate_flag = br.flag();
        }
        vui.flags.video_signal_type_present_flag = br.flag();
        if (vui.flags.video_signal_type_present_flag) {
            vui.video_format = static_cast<uint8_t>(br.u(3));
            vui.flags.video_full_range_flag = br.flag();
            vui.flags.colour_description_present_flag = br.flag();
            if (vui.flags.colour_description_present_flag) {
                vui.colour_primaries = static_cast<uint8_t>(br.u(8));
                vui.transfer_characteristics = static_cast<uint8_t>(br.u(8));
                vui.matrix_coeffs = static_cast<uint8_t>(br.u(8));
            }
        }
        vui.flags.chroma_loc_info_present_flag = br.flag();
        if (vui.flags.chroma_loc_info_present_flag) {
            vui.chroma_sample_loc_type_top_field = static_cast<uint8_t>(br.ue());
            vui.chroma_sample_loc_type_bottom_field = static_cast<uint8_t>(br.ue());
        }
        vui.flags.neutral_chroma_indication_flag = br.flag();
        vui.flags.field_seq_flag = br.flag();
        vui.flags.frame_field_info_present_flag = br.flag();
        vui.flags.default_display_window_flag = br.flag();
        if (vui.flags.default_display_window_flag) {
            vui.def_disp_win_left_offset = static_cast<uint16_t>(br.ue());
            vui.def_disp_win_right_offset = static_cast<uint16_t>(br.ue());
            vui.def_disp_win_top_offset = static_cast<uint16_t>(br.ue());
            vui.def_disp_win_bottom_offset = static_cast<uint16_t>(br.ue());
        }
        vui.flags.vui_timing_info_present_flag = br.flag();
        if (vui.flags.vui_timing_info_present_flag) {
            vui.vui_num_units_in_tick = br.u(32);
            vui.vui_time_scale = br.u(32);
            vui.flags.vui_poc_proportional_to_timing_flag = br.flag();
            if (vui.flags.vui_poc_proportional_to_timing_flag) {
                vui.vui_num_ticks_poc_diff_one_minus1 = br.ue();
            }
            if (br.flag()) {
                skipHrd(br, true, s.sps_max_sub_layers_minus1);
            }
        }
        vui.flags.bitstream_restriction_flag = br.flag();
        if (vui.flags.bitstream_restriction_flag) {
            vui.flags.tiles_fixed_structure_flag = br.flag();
            vui.flags.motion_vectors_over_pic_boundaries_flag = br.flag();
            vui.flags.restricted_ref_pic_lists_flag = br.flag();
            vui.min_spatial_segmentation_idc = static_cast<uint16_t>(br.ue());
            vui.max_bytes_per_pic_denom = static_cast<uint8_t>(br.ue());
            vui.max_bits_per_min_cu_denom = static_cast<uint8_t>(br.ue());
            vui.log2_max_mv_length_horizontal = static_cast<uint8_t>(br.ue());
            vui.log2_max_mv_length_vertical = static_cast<uint8_t>(br.ue());
        }
        // HRD parameters are not passed on.
        vui.flags.vui_hrd_parameters_present_flag = 0;
    }
    s.flags.sps_extension_present_flag = br.flag();
    if (s.flags.sps_extension_present_flag) {
        s.flags.sps_range_extension_flag = br.flag();
        br.flag();
        br.flag();
        s.flags.sps_scc_extension_flag = br.flag();
        br.u(4);
        if (s.flags.sps_range_extension_flag) {
            s.flags.transform_skip_rotation_enabled_flag = br.flag();
            s.flags.transform_skip_context_enabled_flag = br.flag();
            s.flags.implicit_rdpcm_enabled_flag = br.flag();
            s.flags.explicit_rdpcm_enabled_flag = br.flag();
            s.flags.extended_precision_processing_flag = br.flag();
            s.flags.intra_smoothing_disabled_flag = br.flag();
            s.flags.high_precision_offsets_enabled_flag = br.flag();
            s.flags.persistent_rice_adaptation_enabled_flag = br.flag();
            s.flags.cabac_bypass_alignment_enabled_flag = br.flag();
        }
    }
    if (br.overrun() && !s.flags.sps_extension_present_flag) {
        ALOGW("SPS %u ends early", id);
    }
    s.pProfileTierLevel = &sps->ptl;
    s.pDecPicBufMgr = &sps->dpbMgr;
    s.pScalingLists = s.flags.scaling_list_enabled_flag ? &sps->scaling : nullptr;
    s.pShortTermRefPicSet = numSets ? sps->stdRps.data() : nullptr;
    s.pLongTermRefPicsSps = s.num_long_term_ref_pics_sps ? &sps->longTerm : nullptr;
    s.pSequenceParameterSetVui = s.flags.vui_parameters_present_flag ? &sps->vui : nullptr;

    auto& slot = mSps[id];
    if (!slot || slot->raw != sps->raw) {
        slot = std::move(sps);
        mParametersDirty = true;
    }
    return true;
}

bool H265Codec::parsePps(const uint8_t* data, size_t size) {
    std::vector<uint8_t> rbsp = unescapeRbsp(data + 2, size - 2);
    BitReader br(rbsp.data(), rbsp.size());
    auto pps = std::make_unique<Pps>();
    pps->raw.assign(data, data + size);
    StdVideoH265PictureParameterSet& p = pps->std;

    const uint32_t id = br.ue();
    const uint32_t spsId = br.ue();
    if (id >= mPps.size() || spsId >= mSps.size()) {
        return false;
    }
    p.pps_pic_parameter_set_id = static_cast<uint8_t>(id);
    p.pps_seq_parameter_set_id = static_cast<uint8_t>(spsId);
    p.flags.dependent_slice_segments_enabled_flag = br.flag();
    p.flags.output_flag_present_flag = br.flag();
    p.num_extra_slice_header_bits = static_cast<uint8_t>(br.u(3));
    p.flags.sign_data_hiding_enabled_flag = br.flag();
    p.flags.cabac_init_present_flag = br.flag();
    p.num_ref_idx_l0_default_active_minus1 = static_cast<uint8_t>(br.ue());
    p.num_ref_idx_l1_default_active_minus1 = static_cast<uint8_t>(br.ue());
    p.init_qp_minus26 = static_cast<int8_t>(br.se());
    p.flags.constrained_intra_pred_flag = br.flag();
    p.flags.transform_skip_enabled_flag = br.flag();
    p.flags.cu_qp_delta_enabled_flag = br.flag();
    if (p.flags.cu_qp_delta_enabled_flag) {
        p.diff_cu_qp_delta_depth = static_cast<uint8_t>(br.ue());
    }
    p.pps_cb_qp_offset = static_cast<int8_t>(br.se());
    p.pps_cr_qp_offset = static_cast<int8_t>(br.se());
    p.flags.pps_slice_chroma_qp_offsets_present_flag = br.flag();
    p.flags.weighted_pred_flag = br.flag();
    p.flags.weighted_bipred_flag = br.flag();
    p.flags.transquant_bypass_enabled_flag = br.flag();
    p.flags.tiles_enabled_flag = br.flag();
    p.flags.entropy_coding_sync_enabled_flag = br.flag();
    if (p.flags.tiles_enabled_flag) {
        const uint32_t cols = br.ue();
        const uint32_t rows = br.ue();
        if (cols >= 20 || rows >= 22) {
            return false;
        }
        p.num_tile_columns_minus1 = static_cast<uint8_t>(cols);
        p.num_tile_rows_minus1 = static_cast<uint8_t>(rows);
        p.flags.uniform_spacing_flag = br.flag();
        if (!p.flags.uniform_spacing_flag) {
            for (uint32_t i = 0; i < cols; ++i) {
                p.column_width_minus1[i] = static_cast<uint16_t>(br.ue());
            }
            for (uint32_t i = 0; i < rows; ++i) {
                p.row_height_minus1[i] = static_cast<uint16_t>(br.ue());
            }
        }
        p.flags.loop_filter_across_tiles_enabled_flag = br.flag();
    }
    p.flags.pps_loop_filter_across_slices_enabled_flag = br.flag();
    p.flags.deblocking_filter_control_present_flag = br.flag();
    if (p.flags.deblocking_filter_control_present_flag) {
        p.flags.deblocking_filter_override_enabled_flag = br.flag();
        p.flags.pps_deblocking_filter_disabled_flag = br.flag();
        if (!p.flags.pps_deblocking_filter_disabled_flag) {
            p.pps_beta_offset_div2 = static_cast<int8_t>(br.se());
            p.pps_tc_offset_div2 = static_cast<int8_t>(br.se());
        }
    }
    p.flags.pps_scaling_list_data_present_flag = br.flag();
    if (p.flags.pps_scaling_list_data_present_flag) {
        parseScalingLists(br, &pps->scaling);
    }
    p.flags.lists_modification_present_flag = br.flag();
    p.log2_parallel_merge_level_minus2 = static_cast<uint8_t>(br.ue());
    p.flags.slice_segment_header_extension_present_flag = br.flag();
    p.flags.pps_extension_present_flag = br.flag();
    if (p.flags.pps_extension_present_flag) {
        p.flags.pps_range_extension_flag = br.flag();
        br.flag();
        br.flag();
        br.flag();
        br.u(4);
        if (p.flags.pps_range_extension_flag) {
            if (p.flags.transform_skip_enabled_flag) {
                p.log2_max_transform_skip_block_size_minus2 = static_cast<uint8_t>(br.ue());
            }
            p.flags.cross_component_prediction_enabled_flag = br.flag();
            p.flags.chroma_qp_offset_list_enabled_flag = br.flag();
            if (p.flags.chroma_qp_offset_list_enabled_flag) {
                p.diff_cu_chroma_qp_offset_depth = static_cast<uint8_t>(br.ue());
                const uint32_t len = br.ue();
                if (len >= 6) {
                    return false;
                }
                p.chroma_qp_offset_list_len_minus1 = static_cast<uint8_t>(len);
                for (uint32_t i = 0; i <= len; ++i) {
                    p.cb_qp_offset_list[i] = static_cast<int8_t>(br.se());
                    p.cr_qp_offset_list[i] = static_cast<int8_t>(br.se());
                }
            }
            p.log2_sao_offset_scale_luma = static_cast<uint8_t>(br.ue());
            p.log2_sao_offset_scale_chroma = static_cast<uint8_t>(br.ue());
        }
    }
    p.pScalingLists = p.flags.pps_scaling_list_data_present_flag ? &pps->scaling : nullptr;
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

bool H265Codec::parseSliceHeader(const uint8_t* data, size_t size, SliceHeader* h) {
    std::vector<uint8_t> rbsp = unescapeRbsp(data + 2, std::min<size_t>(size - 2, 2048));
    BitReader br(rbsp.data(), rbsp.size());
    h->nalType = (data[0] >> 1) & 0x3f;
    h->temporalId = (data[1] & 7) - 1;
    h->firstSlice = br.flag();
    if (isIrap(h->nalType)) {
        h->noOutputOfPriorPics = br.flag();
    }
    h->ppsId = br.ue();
    if (h->ppsId >= mPps.size() || !mPps[h->ppsId]) {
        return false;
    }
    const Pps& pps = *mPps[h->ppsId];
    if (!mSps[pps.std.pps_seq_parameter_set_id]) {
        return false;
    }
    const Sps& sps = *mSps[pps.std.pps_seq_parameter_set_id];
    const StdVideoH265SequenceParameterSet& s = sps.std;
    if (!h->firstSlice) {
        if (pps.std.flags.dependent_slice_segments_enabled_flag) {
            h->dependent = br.flag();
        }
        const uint32_t ctbLog2 =
                s.log2_min_luma_coding_block_size_minus3 + 3 +
                s.log2_diff_max_min_luma_coding_block_size;
        const uint32_t ctb = 1u << ctbLog2;
        const uint32_t ctbs = ((s.pic_width_in_luma_samples + ctb - 1) / ctb) *
                              ((s.pic_height_in_luma_samples + ctb - 1) / ctb);
        br.u(ceilLog2(ctbs));
    }
    if (h->dependent || !h->firstSlice) {
        // Only the first slice segment's header describes the picture.
        return !br.overrun();
    }
    br.u(pps.std.num_extra_slice_header_bits);
    br.ue();
    if (pps.std.flags.output_flag_present_flag) {
        h->picOutput = br.flag();
    }
    if (s.flags.separate_colour_plane_flag) {
        br.u(2);
    }
    if (isIdr(h->nalType)) {
        return !br.overrun();
    }
    const uint32_t lsbBits = s.log2_max_pic_order_cnt_lsb_minus4 + 4;
    h->pocLsb = br.u(lsbBits);
    h->rpsFromSps = br.flag();
    if (!h->rpsFromSps) {
        const size_t start = br.position();
        if (!parseShortTermRps(br, sps, s.num_short_term_ref_pic_sets, &h->rps, nullptr,
                               &h->refRpsDeltas)) {
            return false;
        }
        h->rpsBits = static_cast<uint32_t>(br.position() - start);
    } else {
        uint32_t idx = 0;
        if (s.num_short_term_ref_pic_sets > 1) {
            idx = br.u(ceilLog2(s.num_short_term_ref_pic_sets));
        }
        if (idx >= s.num_short_term_ref_pic_sets) {
            return false;
        }
        h->rps = sps.rps[idx];
    }
    if (s.flags.long_term_ref_pics_present_flag) {
        uint32_t numSps = 0;
        if (s.num_long_term_ref_pics_sps > 0) {
            numSps = br.ue();
        }
        const uint32_t numPics = br.ue();
        if (numSps + numPics > 32) {
            return false;
        }
        h->numLongTerm = numSps + numPics;
        for (uint32_t i = 0; i < h->numLongTerm; ++i) {
            if (i < numSps) {
                uint32_t idx = 0;
                if (s.num_long_term_ref_pics_sps > 1) {
                    idx = br.u(ceilLog2(s.num_long_term_ref_pics_sps));
                }
                idx = std::min<uint32_t>(idx, 31);
                h->pocLsbLt[i] = static_cast<int32_t>(sps.longTerm.lt_ref_pic_poc_lsb_sps[idx]);
                h->usedLt[i] = (sps.longTerm.used_by_curr_pic_lt_sps_flag >> idx) & 1;
            } else {
                h->pocLsbLt[i] = static_cast<int32_t>(br.u(lsbBits));
                h->usedLt[i] = br.flag();
            }
            h->msbPresentLt[i] = br.flag();
            int32_t cycle = 0;
            if (h->msbPresentLt[i]) {
                cycle = static_cast<int32_t>(br.ue());
            }
            // (7-52): cycles accumulate within the SPS and the slice lists.
            if (i != 0 && i != numSps) {
                cycle += h->deltaPocMsbCycleLt[i - 1];
            }
            h->deltaPocMsbCycleLt[i] = cycle;
        }
    }
    return !br.overrun();
}

bool H265Codec::decode(const uint8_t* data, size_t size, uint64_t frameIndex, bool config,
                       CodecSink& sink) {
    for (const NalUnit& nal : splitAnnexB(data, size)) {
        if (nal.size < 3) {
            continue;
        }
        const uint32_t type = (nal.data[0] >> 1) & 0x3f;
        const uint32_t layer = ((nal.data[0] & 1) << 5) | (nal.data[1] >> 3);
        if (layer != 0) {
            continue;
        }
        if (type == kNalVps || type == kNalSps || type == kNalPps) {
            if (mPending) {
                if (!finishPicture(sink)) {
                    return false;
                }
            }
            bool ok = type == kNalVps   ? parseVps(nal.data, nal.size)
                      : type == kNalSps ? parseSps(nal.data, nal.size)
                                        : parsePps(nal.data, nal.size);
            if (!ok) {
                ALOGW("Ignoring an unreadable parameter set (NAL type %u)", type);
            }
            continue;
        }
        if (type == kNalEos || type == kNalEob) {
            if (mPending && !finishPicture(sink)) {
                return false;
            }
            mFirstPicture = true;
            continue;
        }
        if (config || !isVcl(type)) {
            continue;
        }
        SliceHeader header;
        if (!parseSliceHeader(nal.data, nal.size, &header)) {
            ALOGW("Dropping a slice segment with an unreadable header");
            continue;
        }
        if (mPending && header.firstSlice) {
            if (!finishPicture(sink)) {
                return false;
            }
        }
        if (!mPending) {
            if (!header.firstSlice) {
                // The picture's first slice segment was lost.
                continue;
            }
            mPending = std::make_unique<PendingPicture>();
            mPending->header = header;
            mPendingFrameIndex = frameIndex;
        }
        mPending->sliceOffsets.push_back(static_cast<uint32_t>(mPending->bitstream.size()));
        static const uint8_t kStartCode[3] = { 0, 0, 1 };
        mPending->bitstream.insert(mPending->bitstream.end(), kStartCode, kStartCode + 3);
        mPending->bitstream.insert(mPending->bitstream.end(), nal.data, nal.data + nal.size);
    }
    if (mPending) {
        return finishPicture(sink);
    }
    return true;
}

bool H265Codec::updateFormat(const Sps& sps, CodecSink& sink) {
    const StdVideoH265SequenceParameterSet& s = sps.std;
    StreamFormat format;
    format.operation = VK_VIDEO_CODEC_OPERATION_DECODE_H265_BIT_KHR;
    format.bitDepth = s.bit_depth_luma_minus8 + 8u;
    StdVideoH265ProfileIdc profile = sps.ptl.general_profile_idc;
    if (profile != STD_VIDEO_H265_PROFILE_IDC_MAIN &&
        profile != STD_VIDEO_H265_PROFILE_IDC_MAIN_10) {
        // Main Still Picture and 4:2:0 range extension streams decode with
        // the Main tools when they declare compatibility, or by bit depth.
        if (sps.profileCompatibility & (1u << (31 - STD_VIDEO_H265_PROFILE_IDC_MAIN))) {
            profile = STD_VIDEO_H265_PROFILE_IDC_MAIN;
        } else if (sps.profileCompatibility & (1u << (31 - STD_VIDEO_H265_PROFILE_IDC_MAIN_10))) {
            profile = STD_VIDEO_H265_PROFILE_IDC_MAIN_10;
        } else {
            profile = format.bitDepth > 8 ? STD_VIDEO_H265_PROFILE_IDC_MAIN_10
                                          : STD_VIDEO_H265_PROFILE_IDC_MAIN;
        }
    }
    if (format.bitDepth > 8) {
        profile = STD_VIDEO_H265_PROFILE_IDC_MAIN_10;
    }
    mProfile.stdProfileIdc = profile;
    format.profileInfo = &mProfile;
    format.profileIdc = profile;
    format.codedWidth = s.pic_width_in_luma_samples;
    format.codedHeight = s.pic_height_in_luma_samples;
    // Conformance window offsets count chroma samples: two luma ones in 4:2:0.
    format.cropLeft = s.conf_win_left_offset * 2;
    format.cropTop = s.conf_win_top_offset * 2;
    uint32_t cropX = (s.conf_win_left_offset + s.conf_win_right_offset) * 2;
    uint32_t cropY = (s.conf_win_top_offset + s.conf_win_bottom_offset) * 2;
    if (cropX >= format.codedWidth || cropY >= format.codedHeight) {
        cropX = cropY = 0;
        format.cropLeft = format.cropTop = 0;
    }
    format.displayWidth = format.codedWidth - cropX;
    format.displayHeight = format.codedHeight - cropY;

    const uint32_t highest = s.sps_max_sub_layers_minus1;
    mMaxDecPicBuffering = sps.dpbMgr.max_dec_pic_buffering_minus1[highest] + 1u;
    mMaxReorder = std::min<uint32_t>(sps.dpbMgr.max_num_reorder_pics[highest],
                                     mMaxDecPicBuffering);
    const uint32_t latencyPlus1 = sps.dpbMgr.max_latency_increase_plus1[highest];
    mMaxLatency = latencyPlus1 ? mMaxReorder + latencyPlus1 - 1 : 0;

    // Every reference plus the picture being decoded, and one spare for a
    // stream that keeps one more than it declares.
    format.dpbSlots = std::min(mMaxDecPicBuffering + 1, 17u);
    format.maxActiveReferences = std::min(mMaxDecPicBuffering, 16u);
    format.reorderDepth = mMaxReorder;
    const auto& vui = sps.vui;
    format.colorAspects = isoColorAspects(
            vui.flags.colour_description_present_flag, vui.colour_primaries,
            vui.transfer_characteristics, vui.matrix_coeffs, vui.flags.video_full_range_flag);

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

bool H265Codec::updateParameters(CodecSink& sink) {
    if (!mParametersDirty) {
        return true;
    }
    std::vector<StdVideoH265VideoParameterSet> vpss;
    std::vector<StdVideoH265SequenceParameterSet> spss;
    std::vector<StdVideoH265PictureParameterSet> ppss;
    for (const auto& vps : mVps) {
        if (vps) {
            vpss.push_back(vps->std);
        }
    }
    for (const auto& sps : mSps) {
        if (sps && mVps[sps->std.sps_video_parameter_set_id]) {
            spss.push_back(sps->std);
        }
    }
    for (const auto& pps : mPps) {
        if (!pps) {
            continue;
        }
        const auto& sps = mSps[pps->std.pps_seq_parameter_set_id];
        if (!sps || !mVps[sps->std.sps_video_parameter_set_id]) {
            continue;
        }
        StdVideoH265PictureParameterSet p = pps->std;
        p.sps_video_parameter_set_id = sps->std.sps_video_parameter_set_id;
        ppss.push_back(p);
    }
    VkVideoDecodeH265SessionParametersAddInfoKHR add{};
    add.sType = VK_STRUCTURE_TYPE_VIDEO_DECODE_H265_SESSION_PARAMETERS_ADD_INFO_KHR;
    add.stdVPSCount = static_cast<uint32_t>(vpss.size());
    add.pStdVPSs = vpss.data();
    add.stdSPSCount = static_cast<uint32_t>(spss.size());
    add.pStdSPSs = spss.data();
    add.stdPPSCount = static_cast<uint32_t>(ppss.size());
    add.pStdPPSs = ppss.data();
    VkVideoDecodeH265SessionParametersCreateInfoKHR info{};
    info.sType = VK_STRUCTURE_TYPE_VIDEO_DECODE_H265_SESSION_PARAMETERS_CREATE_INFO_KHR;
    info.maxStdVPSCount = static_cast<uint32_t>(mVps.size());
    info.maxStdSPSCount = static_cast<uint32_t>(mSps.size());
    info.maxStdPPSCount = static_cast<uint32_t>(mPps.size());
    info.pParametersAddInfo = &add;
    if (!sink.setParameters(&info)) {
        return false;
    }
    mParametersDirty = false;
    return true;
}

void H265Codec::removeUnused() {
    mDpb.erase(std::remove_if(mDpb.begin(), mDpb.end(),
                              [](const Picture& pic) {
                                  return !pic.shortTerm && !pic.longTerm && !pic.waitingOutput;
                              }),
               mDpb.end());
}

void H265Codec::bump(CodecSink& sink, bool beforeDecode) {
    while (true) {
        uint32_t waiting = 0;
        bool latencyReached = false;
        Picture* first = nullptr;
        for (Picture& pic : mDpb) {
            if (!pic.waitingOutput) {
                continue;
            }
            ++waiting;
            if (mMaxLatency && pic.latency >= mMaxLatency) {
                latencyReached = true;
            }
            if (!first || pic.poc < first->poc) {
                first = &pic;
            }
        }
        // C.5.2.2: the DPB also makes room for the picture about to decode.
        const bool full = beforeDecode && mDpb.size() >= mMaxDecPicBuffering;
        if (!first || !(waiting > mMaxReorder || latencyReached || full)) {
            break;
        }
        first->waitingOutput = false;
        sink.output(first->id, first->frameIndex);
        removeUnused();
    }
}

void H265Codec::outputAll(CodecSink& sink) {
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
    removeUnused();
}

void H265Codec::discardAll(CodecSink& sink) {
    for (Picture& pic : mDpb) {
        if (pic.waitingOutput) {
            pic.waitingOutput = false;
            sink.discard(pic.id, pic.frameIndex);
        }
    }
    removeUnused();
}

int32_t H265Codec::freeSlot() const {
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

bool H265Codec::finishPicture(CodecSink& sink) {
    std::unique_ptr<PendingPicture> pending = std::move(mPending);
    const uint64_t frameIndex = mPendingFrameIndex;
    const SliceHeader& h = pending->header;
    const Pps& pps = *mPps[h.ppsId];
    const uint32_t spsId = pps.std.pps_seq_parameter_set_id;
    if (!mSps[spsId]) {
        return true;
    }
    const Sps& sps = *mSps[spsId];
    const StdVideoH265SequenceParameterSet& s = sps.std;
    if (s.chroma_format_idc != STD_VIDEO_H265_CHROMA_FORMAT_IDC_420 ||
        s.bit_depth_luma_minus8 != s.bit_depth_chroma_minus8 || s.bit_depth_luma_minus8 > 2) {
        ALOGE("Only 4:2:0 H.265 up to 10 bits decodes in hardware");
        return false;
    }
    if (!mVps[s.sps_video_parameter_set_id]) {
        ALOGW("Picture before its VPS; dropped");
        return true;
    }

    const bool irap = isIrap(h.nalType);
    if (!mStarted) {
        if (!irap) {
            return true;
        }
        mStarted = true;
    }
    // NoRaslOutputFlag: IDR, BLA, the first picture and the first after an
    // end of sequence start a new coded video sequence.
    bool noRaslOutput = false;
    if (irap) {
        noRaslOutput = isIdr(h.nalType) || h.nalType <= 18 || mFirstPicture;
        mSkipRasl = noRaslOutput;
    }
    if (isRasl(h.nalType) && mSkipRasl) {
        // Its leading references precede the random access point.
        return true;
    }
    const bool firstOfSequence = irap && noRaslOutput;
    const bool wasFirst = mFirstPicture;
    mFirstPicture = false;

    if (firstOfSequence) {
        // C.5.2.2: the pictures before the new sequence leave the DPB.
        if (!wasFirst && h.noOutputOfPriorPics) {
            discardAll(sink);
        } else {
            outputAll(sink);
        }
        for (Picture& pic : mDpb) {
            pic.shortTerm = false;
            pic.longTerm = false;
            pic.slot = -1;
        }
        removeUnused();
    }
    if (firstOfSequence || mActiveSpsId == UINT32_MAX) {
        if (!updateFormat(sps, sink)) {
            return false;
        }
        mActiveSpsId = spsId;
    }
    if (!updateParameters(sink)) {
        return false;
    }

    // Picture order count (8.3.1).
    const int32_t maxLsb = 1 << (s.log2_max_pic_order_cnt_lsb_minus4 + 4);
    int32_t msb = 0;
    const int32_t lsb = static_cast<int32_t>(h.pocLsb);
    if (!firstOfSequence) {
        if (lsb < mPrevTid0PocLsb && (mPrevTid0PocLsb - lsb) >= maxLsb / 2) {
            msb = mPrevTid0PocMsb + maxLsb;
        } else if (lsb > mPrevTid0PocLsb && (lsb - mPrevTid0PocLsb) > maxLsb / 2) {
            msb = mPrevTid0PocMsb - maxLsb;
        } else {
            msb = mPrevTid0PocMsb;
        }
    }
    const int32_t poc = msb + lsb;
    if (h.temporalId == 0 && !isRasl(h.nalType) && !isRadl(h.nalType) && !isSlnr(h.nalType)) {
        mPrevTid0PocLsb = lsb;
        mPrevTid0PocMsb = msb;
    }

    // Reference picture set (8.3.2).
    int32_t stBefore[16];
    int32_t stAfter[16];
    int32_t stFoll[32];
    uint32_t nBefore = 0;
    uint32_t nAfter = 0;
    uint32_t nFoll = 0;
    if (!isIdr(h.nalType)) {
        for (uint32_t i = 0; i < h.rps.numNegative; ++i) {
            if (h.rps.usedS0[i]) {
                stBefore[nBefore++] = poc + h.rps.deltaPocS0[i];
            } else {
                stFoll[nFoll++] = poc + h.rps.deltaPocS0[i];
            }
        }
        for (uint32_t i = 0; i < h.rps.numPositive; ++i) {
            if (h.rps.usedS1[i]) {
                stAfter[nAfter++] = poc + h.rps.deltaPocS1[i];
            } else {
                stFoll[nFoll++] = poc + h.rps.deltaPocS1[i];
            }
        }
    }
    Picture* ltCurr[16] = {};
    uint32_t nLtCurr = 0;
    std::vector<Picture*> keep;
    for (uint32_t i = 0; i < h.numLongTerm; ++i) {
        int32_t pocLt = h.pocLsbLt[i];
        if (h.msbPresentLt[i]) {
            pocLt += poc - h.deltaPocMsbCycleLt[i] * maxLsb - (poc & (maxLsb - 1));
        }
        Picture* found = nullptr;
        for (Picture& pic : mDpb) {
            if (!pic.shortTerm && !pic.longTerm) {
                continue;
            }
            const int32_t value = h.msbPresentLt[i] ? pic.poc : (pic.poc & (maxLsb - 1));
            if (value == pocLt) {
                found = &pic;
                break;
            }
        }
        if (found) {
            keep.push_back(found);
        }
        if (h.usedLt[i] && nLtCurr < 16) {
            ltCurr[nLtCurr++] = found;
        }
    }
    auto findShortTerm = [this](int32_t value) -> Picture* {
        for (Picture& pic : mDpb) {
            if (pic.shortTerm && pic.poc == value) {
                return &pic;
            }
        }
        return nullptr;
    };
    Picture* before[16] = {};
    Picture* after[16] = {};
    for (uint32_t i = 0; i < nBefore; ++i) {
        before[i] = findShortTerm(stBefore[i]);
    }
    for (uint32_t i = 0; i < nAfter; ++i) {
        after[i] = findShortTerm(stAfter[i]);
    }
    std::vector<Picture*> foll;
    for (uint32_t i = 0; i < nFoll; ++i) {
        if (Picture* pic = findShortTerm(stFoll[i])) {
            foll.push_back(pic);
        }
    }
    // Long-term pictures first, then drop every reference outside the set.
    for (Picture* pic : keep) {
        pic->shortTerm = false;
        pic->longTerm = true;
    }
    for (Picture& pic : mDpb) {
        bool inSet = std::find(keep.begin(), keep.end(), &pic) != keep.end() ||
                     std::find(foll.begin(), foll.end(), &pic) != foll.end() ||
                     std::find(before, before + nBefore, &pic) != before + nBefore ||
                     std::find(after, after + nAfter, &pic) != after + nAfter;
        if (!inSet) {
            pic.shortTerm = false;
            pic.longTerm = false;
            pic.slot = -1;
        }
    }
    for (uint32_t i = 0; i < nBefore; ++i) {
        if (!before[i]) {
            ALOGW("Reference POC %d is missing", stBefore[i]);
        }
    }
    // Slots, not pointers: removing pictures below moves the DPB entries.
    uint8_t beforeSlots[8];
    uint8_t afterSlots[8];
    uint8_t ltSlots[8];
    std::memset(beforeSlots, STD_VIDEO_H265_NO_REFERENCE_PICTURE, sizeof(beforeSlots));
    std::memset(afterSlots, STD_VIDEO_H265_NO_REFERENCE_PICTURE, sizeof(afterSlots));
    std::memset(ltSlots, STD_VIDEO_H265_NO_REFERENCE_PICTURE, sizeof(ltSlots));
    for (uint32_t i = 0; i < nBefore && i < 8; ++i) {
        if (before[i]) {
            beforeSlots[i] = static_cast<uint8_t>(before[i]->slot);
        }
    }
    for (uint32_t i = 0; i < nAfter && i < 8; ++i) {
        if (after[i]) {
            afterSlots[i] = static_cast<uint8_t>(after[i]->slot);
        }
    }
    for (uint32_t i = 0; i < nLtCurr && i < 8; ++i) {
        if (ltCurr[i]) {
            ltSlots[i] = static_cast<uint8_t>(ltCurr[i]->slot);
        }
    }

    // C.5.2.2: output and removal before the current picture decodes.
    if (!firstOfSequence) {
        removeUnused();
        bump(sink, true);
    }

    Picture current;
    current.frameIndex = frameIndex;
    current.poc = poc;
    current.slot = freeSlot();
    if (current.slot < 0) {
        ALOGE("No free reference slot");
        return false;
    }

    StdVideoDecodeH265PictureInfo std{};
    std.flags.IrapPicFlag = irap;
    std.flags.IdrPicFlag = isIdr(h.nalType);
    std.flags.IsReference = !isSlnr(h.nalType) || h.temporalId < s.sps_max_sub_layers_minus1;
    std.flags.short_term_ref_pic_set_sps_flag = h.rpsFromSps;
    std.sps_video_parameter_set_id = s.sps_video_parameter_set_id;
    std.pps_seq_parameter_set_id = static_cast<uint8_t>(spsId);
    std.pps_pic_parameter_set_id = static_cast<uint8_t>(h.ppsId);
    std.NumDeltaPocsOfRefRpsIdx = static_cast<uint8_t>(h.rpsFromSps ? 0 : h.refRpsDeltas);
    std.PicOrderCntVal = poc;
    std.NumBitsForSTRefPicSetInSlice = static_cast<uint16_t>(h.rpsFromSps ? 0 : h.rpsBits);
    std::memcpy(std.RefPicSetStCurrBefore, beforeSlots, sizeof(beforeSlots));
    std::memcpy(std.RefPicSetStCurrAfter, afterSlots, sizeof(afterSlots));
    std::memcpy(std.RefPicSetLtCurr, ltSlots, sizeof(ltSlots));

    VkVideoDecodeH265PictureInfoKHR info{};
    info.sType = VK_STRUCTURE_TYPE_VIDEO_DECODE_H265_PICTURE_INFO_KHR;
    info.pStdPictureInfo = &std;
    info.sliceSegmentCount = static_cast<uint32_t>(pending->sliceOffsets.size());
    info.pSliceSegmentOffsets = pending->sliceOffsets.data();

    DecodeRequest request;
    request.pictureInfo = &info;
    request.bitstream = pending->bitstream.data();
    request.bitstreamSize = pending->bitstream.size();
    for (Picture& pic : mDpb) {
        if (pic.slot < 0 || (!pic.shortTerm && !pic.longTerm)) {
            continue;
        }
        if (request.references.size() >= mFormat.maxActiveReferences) {
            break;
        }
        pic.refInfo = {};
        pic.refInfo.flags.used_for_long_term_reference = pic.longTerm;
        pic.refInfo.PicOrderCntVal = pic.poc;
        pic.slotInfo = {};
        pic.slotInfo.sType = VK_STRUCTURE_TYPE_VIDEO_DECODE_H265_DPB_SLOT_INFO_KHR;
        pic.slotInfo.pStdReferenceInfo = &pic.refInfo;
        request.references.push_back({ pic.slot, &pic.slotInfo });
    }
    // RADV takes a picture without a setup slot as no reference: every
    // picture reconstructs into its own slot.
    StdVideoDecodeH265ReferenceInfo setupRef{};
    setupRef.PicOrderCntVal = poc;
    VkVideoDecodeH265DpbSlotInfoKHR setupInfo{};
    setupInfo.sType = VK_STRUCTURE_TYPE_VIDEO_DECODE_H265_DPB_SLOT_INFO_KHR;
    setupInfo.pStdReferenceInfo = &setupRef;
    request.setupSlot = current.slot;
    request.setupSlotInfo = &setupInfo;

    current.id = sink.decode(request);
    if (current.id == kNoPicture) {
        return false;
    }

    // C.5.2.3: the decoded picture is a short-term reference and waits for
    // display when it is output at all.
    for (Picture& pic : mDpb) {
        if (pic.waitingOutput) {
            ++pic.latency;
        }
    }
    current.shortTerm = true;
    current.waitingOutput = h.picOutput;
    if (!h.picOutput) {
        sink.discard(current.id, frameIndex);
    }
    mDpb.push_back(current);
    bump(sink, false);
    return true;
}

void H265Codec::drain(CodecSink& sink) {
    mPending.reset();
    outputAll(sink);
}

void H265Codec::flush() {
    mPending.reset();
    mDpb.clear();
    mStarted = false;
    mFirstPicture = true;
    mSkipRasl = false;
    mPrevTid0PocLsb = 0;
    mPrevTid0PocMsb = 0;
}

bool H265Codec::holdsFrame(uint64_t frameIndex) const {
    return std::any_of(mDpb.begin(), mDpb.end(), [frameIndex](const Picture& pic) {
        return pic.waitingOutput && pic.frameIndex == frameIndex;
    });
}

}  // namespace droidloom::vkc2
