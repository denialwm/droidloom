/*
 * Copyright 2026 Denial OS / Droidloom Contributors
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 */

#define LOG_TAG "DroidloomVkVp9"

#include "Vp9.h"

#include <algorithm>
#include <cstring>

#include <log/log.h>

#include "BitReader.h"
#include "ColorAspects.h"

namespace droidloom::vkc2 {

namespace {

constexpr uint32_t kSlots = STD_VIDEO_VP9_NUM_REF_FRAMES + 1;

// VP9's su(n): n magnitude bits, then the sign.
int32_t readSigned(BitReader& br, unsigned bits) {
    int32_t value = static_cast<int32_t>(br.u(bits));
    return br.flag() ? -value : value;
}

int32_t readDeltaQ(BitReader& br) {
    return br.flag() ? readSigned(br, 4) : 0;
}

uint8_t readProb(BitReader& br) {
    return br.flag() ? static_cast<uint8_t>(br.u(8)) : 255;
}

// The ISO/IEC 23091-2 code points behind a VP9 color space.
C2StreamColorAspectsInfo::input colorAspects(const StdVideoVP9ColorConfig& color) {
    const bool full = color.flags.color_range;
    switch (color.color_space) {
        case STD_VIDEO_VP9_COLOR_SPACE_BT_601:
        case STD_VIDEO_VP9_COLOR_SPACE_SMPTE_170: return isoColorAspects(true, 6, 6, 6, full);
        case STD_VIDEO_VP9_COLOR_SPACE_BT_709: return isoColorAspects(true, 1, 1, 1, full);
        case STD_VIDEO_VP9_COLOR_SPACE_SMPTE_240: return isoColorAspects(true, 7, 7, 7, full);
        case STD_VIDEO_VP9_COLOR_SPACE_BT_2020: return isoColorAspects(true, 9, 14, 9, full);
        default: return isoColorAspects(false, 2, 2, 2, full);
    }
}

}  // namespace

Vp9Codec::Vp9Codec() {
    mProfile.sType = VK_STRUCTURE_TYPE_VIDEO_DECODE_VP9_PROFILE_INFO_KHR;
    setupPastIndependence();
}

Vp9Codec::~Vp9Codec() = default;

void Vp9Codec::setupPastIndependence() {
    mLoopFilter.flags.loop_filter_delta_enabled = 1;
    mLoopFilter.loop_filter_ref_deltas[0] = 1;
    mLoopFilter.loop_filter_ref_deltas[1] = 0;
    mLoopFilter.loop_filter_ref_deltas[2] = -1;
    mLoopFilter.loop_filter_ref_deltas[3] = -1;
    mLoopFilter.loop_filter_mode_deltas[0] = 0;
    mLoopFilter.loop_filter_mode_deltas[1] = 0;
    std::memset(mSegmentation.FeatureEnabled, 0, sizeof(mSegmentation.FeatureEnabled));
    std::memset(mSegmentation.FeatureData, 0, sizeof(mSegmentation.FeatureData));
    mSegmentation.flags.segmentation_abs_or_delta_update = 0;
}

int32_t Vp9Codec::freeSlot() const {
    for (uint32_t slot = 0; slot < kSlots; ++slot) {
        bool used = std::any_of(mFrames.begin(), mFrames.end(), [slot](const auto& f) {
            return f->slot == static_cast<int32_t>(slot);
        });
        if (!used) {
            return static_cast<int32_t>(slot);
        }
    }
    return -1;
}

void Vp9Codec::release(const std::shared_ptr<Frame>& frame, CodecSink& sink) {
    if (frame->refs != 0) {
        return;
    }
    if (!frame->shown) {
        // A hidden frame that was never shown: its buffer goes back.
        sink.discard(frame->id, frame->frameIndex);
        frame->shown = true;
    }
    mFrames.erase(std::remove(mFrames.begin(), mFrames.end(), frame), mFrames.end());
}

bool Vp9Codec::updateFormat(uint32_t width, uint32_t height, CodecSink& sink) {
    StreamFormat format;
    format.operation = VK_VIDEO_CODEC_OPERATION_DECODE_VP9_BIT_KHR;
    format.bitDepth = mColor.BitDepth;
    mProfile.stdProfile = static_cast<StdVideoVP9Profile>(mProfileIdc);
    format.profileInfo = &mProfile;
    format.profileIdc = mProfileIdc;
    format.codedWidth = width;
    format.codedHeight = height;
    format.displayWidth = width;
    format.displayHeight = height;
    format.dpbSlots = kSlots;
    format.maxActiveReferences = STD_VIDEO_VP9_REFS_PER_FRAME;
    // Hidden frames wait for a later packet to show them.
    format.reorderDepth = 2;
    format.colorAspects = colorAspects(mColor);
    if (format.sessionEquals(mFormat)) {
        mFormat = format;
        return sink.setFormat(format);
    }
    if (!sink.setFormat(format)) {
        mFormat = StreamFormat();
        return false;
    }
    mFormat = format;
    return true;
}

bool Vp9Codec::decodeFrame(const uint8_t* data, size_t size, uint64_t frameIndex,
                           CodecSink& sink) {
    BitReader br(data, size);
    if (br.u(2) != 2) {
        ALOGW("Not a VP9 frame");
        return true;
    }
    uint32_t profile = br.u(1);
    profile |= br.u(1) << 1;
    if (profile == 3) {
        br.u(1);
    }
    if (br.flag()) {
        // show_existing_frame
        const uint32_t idx = br.u(3);
        std::shared_ptr<Frame> frame = mRefs[idx];
        mLastShowFrame = true;
        if (!frame) {
            return true;
        }
        if (frame->shown) {
            // The picture went to the display already; Codec2 cannot show
            // one buffer twice.
            ALOGW("Frame shown again; dropped");
            return true;
        }
        frame->shown = true;
        sink.output(frame->id, frameIndex);
        return true;
    }

    StdVideoDecodeVP9PictureInfo std{};
    std.profile = static_cast<StdVideoVP9Profile>(profile);
    const bool keyFrame = br.u(1) == STD_VIDEO_VP9_FRAME_TYPE_KEY;
    std.frame_type = keyFrame ? STD_VIDEO_VP9_FRAME_TYPE_KEY : STD_VIDEO_VP9_FRAME_TYPE_NON_KEY;
    std.flags.show_frame = br.flag();
    std.flags.error_resilient_mode = br.flag();

    auto readColorConfig = [&]() {
        StdVideoVP9ColorConfig color{};
        color.BitDepth = 8;
        if (profile >= 2) {
            color.BitDepth = br.flag() ? 12 : 10;
        }
        color.color_space = static_cast<StdVideoVP9ColorSpace>(br.u(3));
        color.subsampling_x = 1;
        color.subsampling_y = 1;
        if (color.color_space != STD_VIDEO_VP9_COLOR_SPACE_RGB) {
            color.flags.color_range = br.flag();
            if (profile == 1 || profile == 3) {
                color.subsampling_x = static_cast<uint8_t>(br.u(1));
                color.subsampling_y = static_cast<uint8_t>(br.u(1));
                br.u(1);
            }
        } else {
            color.flags.color_range = 1;
            color.subsampling_x = 0;
            color.subsampling_y = 0;
            if (profile == 1 || profile == 3) {
                br.u(1);
            }
        }
        return color;
    };
    auto syncCode = [&]() { return br.u(8) == 0x49 && br.u(8) == 0x83 && br.u(8) == 0x42; };

    uint32_t width = 0;
    uint32_t height = 0;
    bool intraOnly = false;
    int32_t refIdx[3] = { -1, -1, -1 };
    if (keyFrame) {
        if (!syncCode()) {
            ALOGW("VP9 key frame without its sync code");
            return true;
        }
        mColor = readColorConfig();
        width = br.u(16) + 1;
        height = br.u(16) + 1;
        if (br.flag()) {
            br.u(16);
            br.u(16);
        }
        std.refresh_frame_flags = 0xff;
        mProfileIdc = profile;
    } else {
        if (!mStarted) {
            return true;
        }
        if (!std.flags.show_frame) {
            intraOnly = br.flag();
        }
        std.flags.intra_only = intraOnly;
        if (!std.flags.error_resilient_mode) {
            std.reset_frame_context = static_cast<uint8_t>(br.u(2));
        }
        if (intraOnly) {
            if (!syncCode()) {
                return true;
            }
            if (profile > 0) {
                mColor = readColorConfig();
            } else {
                mColor = StdVideoVP9ColorConfig{};
                mColor.BitDepth = 8;
                mColor.color_space = STD_VIDEO_VP9_COLOR_SPACE_BT_601;
                mColor.subsampling_x = 1;
                mColor.subsampling_y = 1;
            }
            std.refresh_frame_flags = static_cast<uint8_t>(br.u(8));
            width = br.u(16) + 1;
            height = br.u(16) + 1;
            if (br.flag()) {
                br.u(16);
                br.u(16);
            }
        } else {
            std.refresh_frame_flags = static_cast<uint8_t>(br.u(8));
            for (int i = 0; i < 3; ++i) {
                refIdx[i] = static_cast<int32_t>(br.u(3));
                if (br.flag()) {
                    std.ref_frame_sign_bias_mask |= static_cast<uint8_t>(1u << (i + 1));
                }
            }
            bool found = false;
            for (int i = 0; i < 3 && !found; ++i) {
                if (br.flag()) {
                    const auto& ref = mRefs[refIdx[i]];
                    if (!ref) {
                        return true;
                    }
                    width = ref->width;
                    height = ref->height;
                    found = true;
                }
            }
            if (!found) {
                width = br.u(16) + 1;
                height = br.u(16) + 1;
            }
            if (br.flag()) {
                br.u(16);
                br.u(16);
            }
            std.flags.allow_high_precision_mv = br.flag();
            if (br.flag()) {
                std.interpolation_filter = STD_VIDEO_VP9_INTERPOLATION_FILTER_SWITCHABLE;
            } else {
                static const StdVideoVP9InterpolationFilter kLiteral[4] = {
                    STD_VIDEO_VP9_INTERPOLATION_FILTER_EIGHTTAP_SMOOTH,
                    STD_VIDEO_VP9_INTERPOLATION_FILTER_EIGHTTAP,
                    STD_VIDEO_VP9_INTERPOLATION_FILTER_EIGHTTAP_SHARP,
                    STD_VIDEO_VP9_INTERPOLATION_FILTER_BILINEAR,
                };
                std.interpolation_filter = kLiteral[br.u(2)];
            }
        }
    }
    if (mColor.subsampling_x != 1 || mColor.subsampling_y != 1 || mColor.BitDepth > 10) {
        ALOGE("Only 4:2:0 VP9 up to 10 bits decodes in hardware");
        return false;
    }
    std.pColorConfig = &mColor;

    if (!std.flags.error_resilient_mode) {
        std.flags.refresh_frame_context = br.flag();
        std.flags.frame_parallel_decoding_mode = br.flag();
    } else {
        std.flags.frame_parallel_decoding_mode = 1;
    }
    std.frame_context_idx = static_cast<uint8_t>(br.u(2));
    const bool frameIsIntra = keyFrame || intraOnly;
    if (frameIsIntra || std.flags.error_resilient_mode) {
        setupPastIndependence();
        if (keyFrame || std.flags.error_resilient_mode || std.reset_frame_context == 3 ||
            std.reset_frame_context == 2) {
            std.frame_context_idx = 0;
        }
    }

    // loop_filter_params()
    mLoopFilter.loop_filter_level = static_cast<uint8_t>(br.u(6));
    mLoopFilter.loop_filter_sharpness = static_cast<uint8_t>(br.u(3));
    mLoopFilter.flags.loop_filter_delta_enabled = br.flag();
    mLoopFilter.flags.loop_filter_delta_update = 0;
    mLoopFilter.update_ref_delta = 0;
    mLoopFilter.update_mode_delta = 0;
    if (mLoopFilter.flags.loop_filter_delta_enabled) {
        mLoopFilter.flags.loop_filter_delta_update = br.flag();
        if (mLoopFilter.flags.loop_filter_delta_update) {
            for (int i = 0; i < 4; ++i) {
                if (br.flag()) {
                    mLoopFilter.update_ref_delta |= static_cast<uint8_t>(1u << i);
                    mLoopFilter.loop_filter_ref_deltas[i] =
                            static_cast<int8_t>(readSigned(br, 6));
                }
            }
            for (int i = 0; i < 2; ++i) {
                if (br.flag()) {
                    mLoopFilter.update_mode_delta |= static_cast<uint8_t>(1u << i);
                    mLoopFilter.loop_filter_mode_deltas[i] =
                            static_cast<int8_t>(readSigned(br, 6));
                }
            }
        }
    }
    std.pLoopFilter = &mLoopFilter;

    // quantization_params()
    std.base_q_idx = static_cast<uint8_t>(br.u(8));
    std.delta_q_y_dc = static_cast<int8_t>(readDeltaQ(br));
    std.delta_q_uv_dc = static_cast<int8_t>(readDeltaQ(br));
    std.delta_q_uv_ac = static_cast<int8_t>(readDeltaQ(br));

    // segmentation_params()
    mSegmentationEnabled = br.flag();
    mSegmentation.flags.segmentation_update_map = 0;
    mSegmentation.flags.segmentation_temporal_update = 0;
    mSegmentation.flags.segmentation_update_data = 0;
    if (mSegmentationEnabled) {
        mSegmentation.flags.segmentation_update_map = br.flag();
        if (mSegmentation.flags.segmentation_update_map) {
            for (int i = 0; i < 7; ++i) {
                mSegmentation.segmentation_tree_probs[i] = readProb(br);
            }
            mSegmentation.flags.segmentation_temporal_update = br.flag();
            for (int i = 0; i < 3; ++i) {
                mSegmentation.segmentation_pred_prob[i] =
                        mSegmentation.flags.segmentation_temporal_update ? readProb(br) : 255;
            }
        }
        mSegmentation.flags.segmentation_update_data = br.flag();
        if (mSegmentation.flags.segmentation_update_data) {
            mSegmentation.flags.segmentation_abs_or_delta_update = br.flag();
            static const unsigned kBits[4] = { 8, 6, 2, 0 };
            static const bool kSigned[4] = { true, true, false, false };
            for (int i = 0; i < 8; ++i) {
                mSegmentation.FeatureEnabled[i] = 0;
                for (int j = 0; j < 4; ++j) {
                    int32_t value = 0;
                    if (br.flag()) {
                        mSegmentation.FeatureEnabled[i] |= static_cast<uint8_t>(1u << j);
                        value = static_cast<int32_t>(br.u(kBits[j]));
                        if (kSigned[j] && br.flag()) {
                            value = -value;
                        }
                    }
                    mSegmentation.FeatureData[i][j] = static_cast<int16_t>(value);
                }
            }
        }
    }
    std.flags.segmentation_enabled = mSegmentationEnabled;
    std.pSegmentation = &mSegmentation;

    // tile_info()
    const uint32_t miCols = (width + 7) >> 3;
    const uint32_t sb64Cols = (miCols + 7) >> 3;
    uint32_t minLog2 = 0;
    while ((64u << minLog2) < sb64Cols) {
        ++minLog2;
    }
    uint32_t maxLog2 = 1;
    while ((sb64Cols >> maxLog2) >= 4) {
        ++maxLog2;
    }
    --maxLog2;
    uint32_t colsLog2 = minLog2;
    while (colsLog2 < maxLog2 && br.flag()) {
        ++colsLog2;
    }
    uint32_t rowsLog2 = br.u(1);
    if (rowsLog2) {
        rowsLog2 += br.u(1);
    }
    std.tile_cols_log2 = static_cast<uint8_t>(colsLog2);
    std.tile_rows_log2 = static_cast<uint8_t>(rowsLog2);

    const uint32_t compressedSize = br.u(16);
    br.byteAlign();
    if (br.overrun()) {
        ALOGW("VP9 frame header ends early");
        return true;
    }
    const uint32_t uncompressedSize = static_cast<uint32_t>(br.position() / 8);
    if (uncompressedSize + compressedSize > size || compressedSize == 0) {
        ALOGW("VP9 frame shorter than its headers");
        return true;
    }

    std.flags.UsePrevFrameMvs = !std.flags.error_resilient_mode && width == mLastWidth &&
                                height == mLastHeight && !mLastIntraOnly && mLastShowFrame;

    if (keyFrame) {
        if (!updateFormat(width, height, sink)) {
            return false;
        }
        mStarted = true;
    } else if (width != mFormat.codedWidth || height != mFormat.codedHeight) {
        if (intraOnly) {
            // References stay valid across a session only at one size.
            ALOGW("VP9 intra-only frame changes the size; dropped");
        } else {
            ALOGW("VP9 reference scaling is not decoded; frame dropped");
        }
        return true;
    }

    VkVideoDecodeVP9PictureInfoKHR info{};
    info.sType = VK_STRUCTURE_TYPE_VIDEO_DECODE_VP9_PICTURE_INFO_KHR;
    info.pStdPictureInfo = &std;
    info.uncompressedHeaderOffset = 0;
    info.compressedHeaderOffset = uncompressedSize;
    info.tilesOffset = uncompressedSize + compressedSize;

    DecodeRequest request;
    request.pictureInfo = &info;
    request.bitstream = data;
    request.bitstreamSize = size;
    for (int i = 0; i < 3; ++i) {
        info.referenceNameSlotIndices[i] = -1;
        if (frameIsIntra) {
            continue;
        }
        const auto& ref = mRefs[refIdx[i]];
        if (!ref || ref->slot < 0) {
            ALOGW("VP9 reference %d is missing", i);
            continue;
        }
        info.referenceNameSlotIndices[i] = ref->slot;
        const bool listed = std::any_of(
                request.references.begin(), request.references.end(),
                [&](const DecodeRequest::Reference& r) { return r.slot == ref->slot; });
        if (!listed) {
            request.references.push_back({ ref->slot, nullptr });
        }
    }
    auto frame = std::make_shared<Frame>();
    frame->frameIndex = frameIndex;
    frame->width = width;
    frame->height = height;
    frame->slot = freeSlot();
    if (frame->slot < 0) {
        ALOGE("No free VP9 reference slot");
        return false;
    }
    request.setupSlot = frame->slot;

    frame->id = sink.decode(request);
    if (frame->id == kNoPicture) {
        return false;
    }
    mFrames.push_back(frame);
    mLastWidth = width;
    mLastHeight = height;
    mLastShowFrame = std.flags.show_frame;
    mLastIntraOnly = intraOnly;

    for (int i = 0; i < 8; ++i) {
        if (!(std.refresh_frame_flags & (1u << i))) {
            continue;
        }
        std::shared_ptr<Frame> old = mRefs[i];
        mRefs[i] = frame;
        ++frame->refs;
        if (old) {
            --old->refs;
            if (old->refs == 0) {
                old->slot = -1;
            }
        }
    }
    if (std.flags.show_frame) {
        frame->shown = true;
        sink.output(frame->id, frameIndex);
    }
    // Frames no reference buffer keeps leave the DPB.
    std::vector<std::shared_ptr<Frame>> unused;
    for (const auto& f : mFrames) {
        if (f->refs == 0) {
            unused.push_back(f);
        }
    }
    for (const auto& f : unused) {
        f->slot = -1;
        release(f, sink);
    }
    return true;
}

bool Vp9Codec::decode(const uint8_t* data, size_t size, uint64_t frameIndex, bool config,
                      CodecSink& sink) {
    if (config || size == 0) {
        return true;
    }
    // A superframe ends with an index of its frames' sizes.
    const uint8_t marker = data[size - 1];
    if ((marker & 0xe0) == 0xc0) {
        const uint32_t frames = (marker & 7) + 1;
        const uint32_t bytes = ((marker >> 3) & 3) + 1;
        const size_t indexSize = 2 + bytes * frames;
        if (size >= indexSize && data[size - indexSize] == marker) {
            const uint8_t* p = data + size - indexSize + 1;
            size_t offset = 0;
            for (uint32_t i = 0; i < frames; ++i) {
                uint32_t frameSize = 0;
                for (uint32_t b = 0; b < bytes; ++b) {
                    frameSize |= static_cast<uint32_t>(*p++) << (8 * b);
                }
                if (offset + frameSize > size - indexSize) {
                    ALOGW("VP9 superframe index overruns the packet");
                    return true;
                }
                if (frameSize && !decodeFrame(data + offset, frameSize, frameIndex, sink)) {
                    return false;
                }
                offset += frameSize;
            }
            return true;
        }
    }
    return decodeFrame(data, size, frameIndex, sink);
}

void Vp9Codec::drain(CodecSink& /*sink*/) {}

void Vp9Codec::flush() {
    // The decoder dropped every picture it held: forget them without
    // telling it again.
    for (auto& ref : mRefs) {
        ref.reset();
    }
    mFrames.clear();
    mStarted = false;
    mLastWidth = 0;
    mLastHeight = 0;
    mLastShowFrame = false;
    mLastIntraOnly = false;
    setupPastIndependence();
}

bool Vp9Codec::holdsFrame(uint64_t /*frameIndex*/) const {
    return false;
}

}  // namespace droidloom::vkc2
