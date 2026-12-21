/*
 * Copyright 2026 Denial OS / Droidloom Contributors
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 */

#pragma once

#include <cstdint>
#include <vector>

#include <C2Config.h>
#include <vulkan/vulkan.h>

namespace droidloom::vkc2 {

// What a stream needs from a video session. A codec reports it before the
// first picture and again whenever its sequence header changes.
struct StreamFormat {
    VkVideoCodecOperationFlagBitsKHR operation = VK_VIDEO_CODEC_OPERATION_NONE_KHR;
    // The codec's VkVideoDecode*ProfileInfoKHR, chained to the profile.
    const void* profileInfo = nullptr;
    uint32_t bitDepth = 8;
    // Coded size the session and the output buffers cover.
    uint32_t codedWidth = 0;
    uint32_t codedHeight = 0;
    // Visible rectangle inside the coded picture.
    uint32_t cropLeft = 0;
    uint32_t cropTop = 0;
    uint32_t displayWidth = 0;
    uint32_t displayHeight = 0;
    // Reference picture slots, including the one a picture decodes into.
    uint32_t dpbSlots = 0;
    uint32_t maxActiveReferences = 0;
    // Pictures the codec may hold back for display order.
    uint32_t reorderDepth = 0;
    C2StreamColorAspectsInfo::input colorAspects{0u};

    bool sessionEquals(const StreamFormat& other) const {
        return operation == other.operation && bitDepth == other.bitDepth &&
               codedWidth == other.codedWidth && codedHeight == other.codedHeight &&
               dpbSlots == other.dpbSlots && maxActiveReferences == other.maxActiveReferences &&
               profileIdc == other.profileIdc;
    }

    // Codec profile the session was made for (stdProfileIdc and the like).
    uint32_t profileIdc = 0;
};

// One picture to decode.
struct DecodeRequest {
    // The codec's VkVideoDecode*PictureInfoKHR, chained to VkVideoDecodeInfoKHR.
    const void* pictureInfo = nullptr;
    // Bitstream bytes to upload; offsets in pictureInfo are relative to it.
    const uint8_t* bitstream = nullptr;
    size_t bitstreamSize = 0;
    // Slot the reconstructed picture goes to, or -1 when no later picture
    // references it.
    int32_t setupSlot = -1;
    // The codec's VkVideoDecode*DpbSlotInfoKHR for the setup slot.
    const void* setupSlotInfo = nullptr;
    struct Reference {
        int32_t slot;
        const void* slotInfo;
    };
    std::vector<Reference> references;
};

// Picture identity the decoder hands out at decode time.
using PictureId = uint32_t;
constexpr PictureId kNoPicture = UINT32_MAX;

// What a codec asks of the Vulkan decoder.
class CodecSink {
public:
    virtual ~CodecSink() = default;

    // Creates or re-creates the video session for `format`. Every picture
    // decoded before stays valid for output.
    virtual bool setFormat(const StreamFormat& format) = 0;

    // Replaces the session parameters (sequence and picture headers). `info`
    // is the codec's VkVideoDecode*SessionParametersCreateInfoKHR.
    virtual bool setParameters(const void* info) = 0;

    // Decodes one picture into a new output buffer. Returns kNoPicture on
    // failure.
    virtual PictureId decode(const DecodeRequest& request) = 0;

    // Shows a decoded picture as the output of the input frame
    // `frameIndex`. A picture is shown at most once.
    virtual void output(PictureId picture, uint64_t frameIndex) = 0;

    // Drops a picture that will never be shown. When `frameIndex` names a
    // frame still waiting for this picture, that frame completes empty.
    virtual void discard(PictureId picture, uint64_t frameIndex) = 0;
};

// Parses one codec's bitstream and decides references and display order.
class VideoCodec {
public:
    virtual ~VideoCodec() = default;

    // Decodes one Codec2 input buffer: codec configuration data when
    // `config`, else one access unit / temporal unit / frame.
    virtual bool decode(const uint8_t* data, size_t size, uint64_t frameIndex, bool config,
                        CodecSink& sink) = 0;

    // End of stream: shows every picture still held for display order.
    virtual void drain(CodecSink& sink) = 0;

    // Forgets every picture (seek). Sequence headers stay known.
    virtual void flush() = 0;

    // True while a picture decoded for `frameIndex` still waits to be shown,
    // so its frame completes later.
    virtual bool holdsFrame(uint64_t frameIndex) const = 0;
};

}  // namespace droidloom::vkc2
