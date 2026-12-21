/*
 * Copyright 2026 Denial OS / Droidloom Contributors
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 */

#pragma once

#include <sys/types.h>

#include <array>
#include <cstdint>
#include <functional>
#include <map>
#include <memory>
#include <unordered_map>
#include <vector>

#include <vulkan/vulkan.h>

#include "Codec.h"
#include "Component.h"
#include "DecoderInterface.h"
#include "VulkanContext.h"

namespace droidloom::vkc2 {

using c2::DecoderIntf;

// True when this backend has a bitstream parser for `codec`.
bool hasParser(DecoderCodec codec);

// A Codec2 video decoder on a Vulkan video decode queue. The codec's parser
// decides references and display order; every picture decodes straight into
// the gralloc buffer Codec2 shows or hands to the app, imported as a
// DMA-BUF image. References stay in a device-local picture array.
class VulkanDecoder : public c2::Component, public CodecSink {
public:
    VulkanDecoder(const std::shared_ptr<DecoderIntf>& intf, c2_node_id_t id,
                  const std::shared_ptr<VulkanContext>& context);
    ~VulkanDecoder() override;

    // CodecSink
    bool setFormat(const StreamFormat& format) override;
    bool setParameters(const void* info) override;
    PictureId decode(const DecodeRequest& request) override;
    void output(PictureId picture, uint64_t frameIndex) override;
    void discard(PictureId picture, uint64_t frameIndex) override;

protected:
    c2_status_t onInit() override;
    c2_status_t onStop() override;
    void onReset() override;
    void onRelease() override;
    c2_status_t onFlush() override;
    void process(const std::unique_ptr<C2Work>& work,
                 const std::shared_ptr<C2BlockPool>& pool) override;
    c2_status_t drain(drain_mode_t mode, const std::shared_ptr<C2BlockPool>& pool) override;

private:
    // A gralloc buffer imported as a decode destination, kept while the
    // buffer cycles through the pool.
    struct OutputImage {
        VkImage image = VK_NULL_HANDLE;
        VkDeviceMemory memory = VK_NULL_HANDLE;
        VkImageView view = VK_NULL_HANDLE;
        uint64_t lastUse = 0;
    };

    struct OutputKey {
        dev_t device;
        ino_t inode;
        uint32_t width;
        uint32_t height;
        bool operator<(const OutputKey& o) const {
            if (device != o.device) return device < o.device;
            if (inode != o.inode) return inode < o.inode;
            if (width != o.width) return width < o.width;
            return height < o.height;
        }
    };

    // One command buffer in flight with its bitstream.
    struct Submission {
        VkCommandBuffer cmd = VK_NULL_HANDLE;
        VkFence fence = VK_NULL_HANDLE;
        VkBuffer bitstream = VK_NULL_HANDLE;
        VkDeviceMemory bitstreamMemory = VK_NULL_HANDLE;
        void* mapped = nullptr;
        VkDeviceSize capacity = 0;
        uint64_t serial = 0;
        bool pending = false;
    };

    struct Picture {
        std::shared_ptr<C2GraphicBlock> block;
        uint64_t serial = 0;
        C2Rect crop;
    };

    void initCodec();
    void releaseVulkan();
    void destroySession();
    bool createSession(const StreamFormat& format, const ProfileCapabilities& caps);
    bool createBitstreamBuffer(Submission& s, VkDeviceSize size);
    void destroyBitstreamBuffer(Submission& s);
    OutputImage* importOutput(const std::shared_ptr<C2GraphicBlock>& block);
    void evictOutputs(bool all);
    void waitSerial(uint64_t serial);
    void waitAll();
    Submission* nextSubmission();
    std::shared_ptr<C2GraphicBlock> fetchBlock();
    void finishWork(uint64_t frameIndex,
                    const std::function<void(const std::unique_ptr<C2Work>&)>& fill);
    void signalError();

    std::shared_ptr<DecoderIntf> mDecIntf;
    std::shared_ptr<VulkanContext> mContext;
    std::unique_ptr<VideoCodec> mCodec;

    VkCommandPool mCommandPool = VK_NULL_HANDLE;
    std::array<Submission, 8> mSubmissions{};
    size_t mNextSubmission = 0;
    uint64_t mSerial = 0;

    // Session state for the current stream format.
    StreamFormat mFormat;
    ProfileCapabilities mCaps;
    VkVideoProfileInfoKHR mProfile{};
    // A copy of the codec's VkVideoDecode*ProfileInfoKHR the session uses.
    union {
        VkVideoDecodeH264ProfileInfoKHR h264;
        VkVideoDecodeH265ProfileInfoKHR h265;
        VkVideoDecodeVP9ProfileInfoKHR vp9;
        VkVideoDecodeAV1ProfileInfoKHR av1;
    } mCodecProfile{};
    VkVideoProfileListInfoKHR mProfileList{};
    VkVideoSessionKHR mSession = VK_NULL_HANDLE;
    std::vector<VkDeviceMemory> mSessionMemory;
    VkVideoSessionParametersKHR mParameters = VK_NULL_HANDLE;
    VkImage mDpbImage = VK_NULL_HANDLE;
    VkDeviceMemory mDpbMemory = VK_NULL_HANDLE;
    VkImageView mDpbView = VK_NULL_HANDLE;
    bool mNeedReset = false;
    bool mDpbUndefined = false;
    uint32_t mBlockWidth = 0;
    uint32_t mBlockHeight = 0;
    uint32_t mReportedWidth = 0;
    uint32_t mReportedHeight = 0;
    bool mSizeChanged = false;
    bool mDelayChanged = false;

    std::map<OutputKey, OutputImage> mOutputs;
    std::unordered_map<PictureId, Picture> mPictures;
    PictureId mNextPicture = 0;

    // The work being processed and the pool it fetches from.
    const std::unique_ptr<C2Work>* mCurrentWork = nullptr;
    std::shared_ptr<C2BlockPool> mPool;
    bool mError = false;
};

}  // namespace droidloom::vkc2
