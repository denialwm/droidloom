/*
 * Copyright 2026 Denial OS / Droidloom Contributors
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 */

#pragma once

#include <array>
#include <cstdint>
#include <memory>
#include <vector>

#include <vk_video/vulkan_video_codec_h265std.h>
#include <vk_video/vulkan_video_codec_h265std_decode.h>
#include <vulkan/vulkan.h>

#include "BitReader.h"
#include "Codec.h"

namespace droidloom::vkc2 {

// H.265 Main and Main 10 (4:2:0) for VK_KHR_video_decode_h265: parameter
// sets, slice segment headers, picture order counts, reference picture sets
// and display order (C.5.2 "bumping").
class H265Codec : public VideoCodec {
public:
    H265Codec();
    ~H265Codec() override;

    bool decode(const uint8_t* data, size_t size, uint64_t frameIndex, bool config,
                CodecSink& sink) override;
    void drain(CodecSink& sink) override;
    void flush() override;
    bool holdsFrame(uint64_t frameIndex) const override;

private:
    // A short-term reference picture set, derived (7.4.8).
    struct ShortTermRps {
        uint32_t numNegative = 0;
        uint32_t numPositive = 0;
        int32_t deltaPocS0[16] = {};
        int32_t deltaPocS1[16] = {};
        bool usedS0[16] = {};
        bool usedS1[16] = {};
        uint32_t numDeltaPocs() const { return numNegative + numPositive; }
    };

    struct Vps {
        StdVideoH265VideoParameterSet std{};
        StdVideoH265ProfileTierLevel ptl{};
        StdVideoH265DecPicBufMgr dpbMgr{};
        std::vector<uint8_t> raw;
    };

    struct Sps {
        StdVideoH265SequenceParameterSet std{};
        StdVideoH265ProfileTierLevel ptl{};
        StdVideoH265DecPicBufMgr dpbMgr{};
        StdVideoH265ScalingLists scaling{};
        std::array<StdVideoH265ShortTermRefPicSet, 64> stdRps{};
        StdVideoH265LongTermRefPicsSps longTerm{};
        StdVideoH265SequenceParameterSetVui vui{};
        std::array<ShortTermRps, 65> rps{};
        uint32_t profileCompatibility = 0;
        std::vector<uint8_t> raw;
    };

    struct Pps {
        StdVideoH265PictureParameterSet std{};
        StdVideoH265ScalingLists scaling{};
        std::vector<uint8_t> raw;
    };

    struct SliceHeader {
        uint32_t nalType = 0;
        uint32_t temporalId = 0;
        bool firstSlice = false;
        bool noOutputOfPriorPics = false;
        uint32_t ppsId = 0;
        bool dependent = false;
        bool picOutput = true;
        uint32_t pocLsb = 0;
        bool rpsFromSps = false;
        ShortTermRps rps;
        uint32_t rpsBits = 0;
        uint32_t refRpsDeltas = 0;
        uint32_t numLongTerm = 0;
        int32_t pocLsbLt[32] = {};
        bool usedLt[32] = {};
        bool msbPresentLt[32] = {};
        int32_t deltaPocMsbCycleLt[32] = {};
    };

    struct Picture {
        PictureId id = kNoPicture;
        uint64_t frameIndex = 0;
        int32_t slot = -1;
        int32_t poc = 0;
        bool shortTerm = false;
        bool longTerm = false;
        bool waitingOutput = false;
        uint32_t latency = 0;
        StdVideoDecodeH265ReferenceInfo refInfo{};
        VkVideoDecodeH265DpbSlotInfoKHR slotInfo{};
    };

    struct PendingPicture {
        SliceHeader header;
        std::vector<uint8_t> bitstream;
        std::vector<uint32_t> sliceOffsets;
    };

    bool parseVps(const uint8_t* data, size_t size);
    bool parseSps(const uint8_t* data, size_t size);
    bool parsePps(const uint8_t* data, size_t size);
    bool parseShortTermRps(BitReader& br, const Sps& sps, uint32_t index, ShortTermRps* out,
                           StdVideoH265ShortTermRefPicSet* stdOut, uint32_t* refDeltas);
    bool parseSliceHeader(const uint8_t* data, size_t size, SliceHeader* out);
    bool finishPicture(CodecSink& sink);
    bool updateFormat(const Sps& sps, CodecSink& sink);
    bool updateParameters(CodecSink& sink);
    void removeUnused();
    void bump(CodecSink& sink, bool beforeDecode);
    void outputAll(CodecSink& sink);
    void discardAll(CodecSink& sink);
    int32_t freeSlot() const;

    std::array<std::unique_ptr<Vps>, 16> mVps;
    std::array<std::unique_ptr<Sps>, 16> mSps;
    std::array<std::unique_ptr<Pps>, 64> mPps;
    bool mParametersDirty = false;
    StreamFormat mFormat;
    VkVideoDecodeH265ProfileInfoKHR mProfile{};
    uint32_t mActiveSpsId = UINT32_MAX;
    uint32_t mMaxDecPicBuffering = 1;
    uint32_t mMaxReorder = 0;
    uint32_t mMaxLatency = 0;

    std::unique_ptr<PendingPicture> mPending;
    uint64_t mPendingFrameIndex = 0;
    std::vector<Picture> mDpb;
    bool mStarted = false;
    // The next IRAP picture starts a new coded video sequence.
    bool mFirstPicture = true;
    // RASL pictures of the last IRAP cannot be decoded.
    bool mSkipRasl = false;
    int32_t mPrevTid0PocLsb = 0;
    int32_t mPrevTid0PocMsb = 0;
};

}  // namespace droidloom::vkc2
