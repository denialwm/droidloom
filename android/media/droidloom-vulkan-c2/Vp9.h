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

#include <vk_video/vulkan_video_codec_vp9std.h>
#include <vk_video/vulkan_video_codec_vp9std_decode.h>
#include <vulkan/vulkan.h>

#include "Codec.h"

namespace droidloom::vkc2 {

// VP9 profiles 0 and 2 (4:2:0, 8 and 10 bits) for VK_KHR_video_decode_vp9:
// superframes, uncompressed frame headers and the eight reference buffers.
// The driver reads the compressed header and adapts probabilities itself.
class Vp9Codec : public VideoCodec {
public:
    Vp9Codec();
    ~Vp9Codec() override;

    bool decode(const uint8_t* data, size_t size, uint64_t frameIndex, bool config,
                CodecSink& sink) override;
    void drain(CodecSink& sink) override;
    void flush() override;
    bool holdsFrame(uint64_t frameIndex) const override;

private:
    // A decoded frame: a picture the decoder holds, in a DPB slot while a
    // reference buffer points at it.
    struct Frame {
        PictureId id = kNoPicture;
        uint64_t frameIndex = 0;
        int32_t slot = -1;
        uint32_t width = 0;
        uint32_t height = 0;
        bool shown = false;
        uint32_t refs = 0;
    };

    bool decodeFrame(const uint8_t* data, size_t size, uint64_t frameIndex, CodecSink& sink);
    bool updateFormat(uint32_t width, uint32_t height, CodecSink& sink);
    void setupPastIndependence();
    void release(const std::shared_ptr<Frame>& frame, CodecSink& sink);
    int32_t freeSlot() const;

    StreamFormat mFormat;
    VkVideoDecodeVP9ProfileInfoKHR mProfile{};
    uint32_t mProfileIdc = 0;
    StdVideoVP9ColorConfig mColor{};
    StdVideoVP9LoopFilter mLoopFilter{};
    StdVideoVP9Segmentation mSegmentation{};
    bool mSegmentationEnabled = false;

    std::array<std::shared_ptr<Frame>, 8> mRefs{};
    // Every frame a reference buffer or the decoder still holds.
    std::vector<std::shared_ptr<Frame>> mFrames;
    bool mStarted = false;
    uint32_t mLastWidth = 0;
    uint32_t mLastHeight = 0;
    bool mLastShowFrame = false;
    bool mLastIntraOnly = false;
};

}  // namespace droidloom::vkc2
