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

#include <vk_video/vulkan_video_codec_h264std.h>
#include <vk_video/vulkan_video_codec_h264std_decode.h>
#include <vulkan/vulkan.h>

#include "Codec.h"

namespace droidloom::vkc2 {

// H.264 progressive frames (Baseline, Main and High, 8-bit 4:2:0) for
// VK_KHR_video_decode_h264: parameter sets, slice headers, picture order
// counts, reference marking and display order. Field pictures are refused.
class H264Codec : public VideoCodec {
public:
    H264Codec();
    ~H264Codec() override;

    bool decode(const uint8_t* data, size_t size, uint64_t frameIndex, bool config,
                CodecSink& sink) override;
    void drain(CodecSink& sink) override;
    void flush() override;
    bool holdsFrame(uint64_t frameIndex) const override;

private:
    struct Sps {
        StdVideoH264SequenceParameterSet std{};
        StdVideoH264ScalingLists scaling{};
        std::array<int32_t, 256> offsetForRefFrame{};
        std::vector<uint8_t> raw;
        bool vuiBitstreamRestriction = false;
        uint32_t maxNumReorderFrames = 0;
        uint32_t maxDecFrameBuffering = 0;
        bool colourDescription = false;
        bool fullRange = false;
        uint32_t primaries = 2;
        uint32_t transfer = 2;
        uint32_t matrix = 2;
    };

    struct Pps {
        StdVideoH264PictureParameterSet std{};
        StdVideoH264ScalingLists scaling{};
        std::vector<uint8_t> raw;
        uint32_t numSliceGroups = 1;
    };

    struct MemoryOp {
        uint32_t op;
        uint32_t differenceOfPicNums = 0;
        uint32_t longTermPicNum = 0;
        uint32_t longTermFrameIdx = 0;
        uint32_t maxLongTermFrameIdxPlus1 = 0;
    };

    struct SliceHeader {
        uint32_t nalRefIdc = 0;
        bool idr = false;
        uint32_t firstMb = 0;
        uint32_t sliceType = 0;
        uint32_t ppsId = 0;
        uint32_t frameNum = 0;
        bool fieldPic = false;
        uint32_t idrPicId = 0;
        uint32_t pocLsb = 0;
        int32_t deltaPocBottom = 0;
        int32_t deltaPoc[2] = { 0, 0 };
        bool noOutputOfPriorPics = false;
        bool longTermReference = false;
        bool adaptiveMarking = false;
        std::vector<MemoryOp> memoryOps;
    };

    // A picture in the decoded picture buffer: a reference, waiting for
    // display, or both.
    struct Picture {
        PictureId id = kNoPicture;
        uint64_t frameIndex = 0;
        int32_t slot = -1;
        bool shortTerm = false;
        bool longTerm = false;
        bool waitingOutput = false;
        uint32_t frameNum = 0;
        int32_t frameNumWrap = 0;
        uint32_t longTermFrameIdx = 0;
        int32_t topPoc = 0;
        int32_t bottomPoc = 0;
        int32_t poc = 0;
        StdVideoDecodeH264ReferenceInfo refInfo{};
        VkVideoDecodeH264DpbSlotInfoKHR slotInfo{};
    };

    struct PendingPicture {
        SliceHeader header;
        std::vector<uint8_t> bitstream;
        std::vector<uint32_t> sliceOffsets;
        bool intra = true;
    };

    bool parseSps(const uint8_t* data, size_t size);
    bool parsePps(const uint8_t* data, size_t size);
    bool parseSliceHeader(const uint8_t* data, size_t size, uint32_t nalType, SliceHeader* out);
    bool finishPicture(uint64_t frameIndex, CodecSink& sink);
    bool updateFormat(const Sps& sps, CodecSink& sink);
    bool updateParameters(CodecSink& sink);
    void computePoc(const Sps& sps, const SliceHeader& h, int32_t* top, int32_t* bottom);
    void markReferences(const Sps& sps, const SliceHeader& h, Picture& current);
    void unmarkReference(Picture& pic);
    void removeUnused(CodecSink& sink);
    void bump(CodecSink& sink, uint32_t maxWaiting);
    void outputAll(CodecSink& sink);
    void discardAll(CodecSink& sink);
    int32_t freeSlot() const;

    std::array<std::unique_ptr<Sps>, 32> mSps;
    std::array<std::unique_ptr<Pps>, 256> mPps;
    bool mParametersDirty = false;
    StreamFormat mFormat;
    VkVideoDecodeH264ProfileInfoKHR mProfile{};
    uint32_t mActiveSpsId = UINT32_MAX;
    uint32_t mDpbCapacity = 0;
    uint32_t mReorderDepth = 0;

    std::unique_ptr<PendingPicture> mPending;
    std::vector<Picture> mDpb;
    bool mStarted = false;

    // Picture order count state.
    int32_t mPrevPocMsb = 0;
    int32_t mPrevPocLsb = 0;
    uint32_t mPrevFrameNum = 0;
    int32_t mPrevFrameNumOffset = 0;
    bool mPrevHadMmco5 = false;
    bool mPrevRefHadMmco5 = false;
    int32_t mPrevRefTopPoc = 0;
    int32_t mMaxLongTermFrameIdx = -1;
};

}  // namespace droidloom::vkc2
