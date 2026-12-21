/*
 * Copyright 2026 Denial OS / Droidloom Contributors
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 */

#define LOG_TAG "DroidloomVkDec"

#include "VulkanDecoder.h"

#include <sys/stat.h>
#include <unistd.h>

#include <algorithm>
#include <chrono>
#include <cinttypes>
#include <cstring>
#include <thread>

#include <C2AllocatorGralloc.h>
#include <android-C2Buffer.h>
#include <cutils/native_handle.h>
#include <log/log.h>
#include <system/graphics.h>
#include <ui/GraphicBufferMapper.h>

#include "H264.h"
#include "H265.h"
#include "Vp9.h"

namespace droidloom::vkc2 {

namespace {

// Gralloc's BufferUsage::VIDEO_DECODER: minigbm lays the buffer out for a
// decoder (rows aligned for the hardware).
constexpr uint64_t kGrallocVideoDecoder = 1ull << 22;
constexpr uint64_t kDrmFormatModLinear = 0;
constexpr uint64_t kDrmFormatModInvalid = 0x00ffffffffffffffull;
constexpr size_t kMaxOutputs = 48;
constexpr VkDeviceSize kMinBitstreamSize = 1 << 20;
constexpr uint64_t kFenceTimeoutNs = 2'000'000'000ull;

uint32_t alignUp(uint32_t v, uint32_t a) {
    return (v + a - 1) / a * a;
}

VkDeviceSize alignUp(VkDeviceSize v, VkDeviceSize a) {
    return a ? (v + a - 1) / a * a : v;
}

// Rows and columns RADV pads a linear decode target to (the profile's
// coding block, at least 32, 64 for H.265 and AV1 on VCN).
uint32_t outputAlignment(VkVideoCodecOperationFlagBitsKHR operation) {
    switch (operation) {
        case VK_VIDEO_CODEC_OPERATION_DECODE_H264_BIT_KHR: return 32;
        case VK_VIDEO_CODEC_OPERATION_DECODE_H265_BIT_KHR: return 64;
        case VK_VIDEO_CODEC_OPERATION_DECODE_AV1_BIT_KHR: return 128;
        default: return 64;
    }
}

}  // namespace

bool hasParser(DecoderCodec codec) {
    return codec == DecoderCodec::AVC || codec == DecoderCodec::HEVC || codec == DecoderCodec::VP9;
}

VulkanDecoder::VulkanDecoder(const std::shared_ptr<DecoderIntf>& intf, c2_node_id_t id,
                             const std::shared_ptr<VulkanContext>& context)
    : c2::Component(std::make_shared<c2::ComponentInterface<DecoderIntf>>(
              c2::decoderComponentName(intf->codec()), id, intf)),
      mDecIntf(intf),
      mContext(context) {}

VulkanDecoder::~VulkanDecoder() {
    releaseVulkan();
}

void VulkanDecoder::initCodec() {
    switch (mDecIntf->codec()) {
        case DecoderCodec::AVC:
            mCodec = std::make_unique<H264Codec>();
            break;
        case DecoderCodec::HEVC:
            mCodec = std::make_unique<H265Codec>();
            break;
        case DecoderCodec::VP9:
            mCodec = std::make_unique<Vp9Codec>();
            break;
        default:
            mCodec.reset();
            break;
    }
}

c2_status_t VulkanDecoder::onInit() {
    initCodec();
    if (!mCodec) {
        return C2_OMITTED;
    }
    const DeviceFunctions& vk = mContext->vk();
    VkDevice dev = mContext->device();
    if (mCommandPool == VK_NULL_HANDLE) {
        VkCommandPoolCreateInfo poolInfo{};
        poolInfo.sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO;
        poolInfo.flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT;
        poolInfo.queueFamilyIndex = mContext->queueFamily();
        if (vk.CreateCommandPool(dev, &poolInfo, nullptr, &mCommandPool) != VK_SUCCESS) {
            mCommandPool = VK_NULL_HANDLE;
            return C2_NO_MEMORY;
        }
        for (Submission& s : mSubmissions) {
            VkCommandBufferAllocateInfo alloc{};
            alloc.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO;
            alloc.commandPool = mCommandPool;
            alloc.level = VK_COMMAND_BUFFER_LEVEL_PRIMARY;
            alloc.commandBufferCount = 1;
            VkFenceCreateInfo fenceInfo{};
            fenceInfo.sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO;
            if (vk.AllocateCommandBuffers(dev, &alloc, &s.cmd) != VK_SUCCESS ||
                vk.CreateFence(dev, &fenceInfo, nullptr, &s.fence) != VK_SUCCESS) {
                releaseVulkan();
                return C2_NO_MEMORY;
            }
        }
    }
    mError = false;
    return C2_OK;
}

c2_status_t VulkanDecoder::onStop() {
    releaseVulkan();
    return C2_OK;
}

void VulkanDecoder::onReset() {
    releaseVulkan();
}

void VulkanDecoder::onRelease() {
    releaseVulkan();
}

c2_status_t VulkanDecoder::onFlush() {
    if (mCodec) {
        mCodec->flush();
    }
    waitAll();
    mPictures.clear();
    // The flushed references are gone: the next picture starts the session
    // from a reset.
    mNeedReset = true;
    return C2_OK;
}

void VulkanDecoder::releaseVulkan() {
    if (!mContext) {
        return;
    }
    const DeviceFunctions& vk = mContext->vk();
    VkDevice dev = mContext->device();
    waitAll();
    mPictures.clear();
    if (mCodec) {
        mCodec->flush();
    }
    destroySession();
    evictOutputs(true);
    for (Submission& s : mSubmissions) {
        destroyBitstreamBuffer(s);
        if (s.fence != VK_NULL_HANDLE) {
            vk.DestroyFence(dev, s.fence, nullptr);
        }
        s = Submission();
    }
    if (mCommandPool != VK_NULL_HANDLE) {
        vk.DestroyCommandPool(dev, mCommandPool, nullptr);
        mCommandPool = VK_NULL_HANDLE;
    }
    mFormat = StreamFormat();
    mReportedWidth = 0;
    mReportedHeight = 0;
}

void VulkanDecoder::destroySession() {
    const DeviceFunctions& vk = mContext->vk();
    VkDevice dev = mContext->device();
    if (mParameters != VK_NULL_HANDLE) {
        vk.DestroyVideoSessionParametersKHR(dev, mParameters, nullptr);
        mParameters = VK_NULL_HANDLE;
    }
    if (mSession != VK_NULL_HANDLE) {
        vk.DestroyVideoSessionKHR(dev, mSession, nullptr);
        mSession = VK_NULL_HANDLE;
    }
    for (VkDeviceMemory memory : mSessionMemory) {
        vk.FreeMemory(dev, memory, nullptr);
    }
    mSessionMemory.clear();
    if (mDpbView != VK_NULL_HANDLE) {
        vk.DestroyImageView(dev, mDpbView, nullptr);
        mDpbView = VK_NULL_HANDLE;
    }
    if (mDpbImage != VK_NULL_HANDLE) {
        vk.DestroyImage(dev, mDpbImage, nullptr);
        mDpbImage = VK_NULL_HANDLE;
    }
    if (mDpbMemory != VK_NULL_HANDLE) {
        vk.FreeMemory(dev, mDpbMemory, nullptr);
        mDpbMemory = VK_NULL_HANDLE;
    }
    // Bitstream buffers carry the session's profile.
    for (Submission& s : mSubmissions) {
        destroyBitstreamBuffer(s);
    }
}

void VulkanDecoder::waitSerial(uint64_t serial) {
    for (Submission& s : mSubmissions) {
        if (s.pending && s.serial <= serial) {
            VkResult res = mContext->vk().WaitForFences(mContext->device(), 1, &s.fence, VK_TRUE,
                                                        kFenceTimeoutNs);
            if (res != VK_SUCCESS) {
                ALOGE("Decode did not finish (%d)", res);
                mError = true;
            }
            s.pending = false;
        }
    }
}

void VulkanDecoder::waitAll() {
    waitSerial(UINT64_MAX);
}

VulkanDecoder::Submission* VulkanDecoder::nextSubmission() {
    Submission& s = mSubmissions[mNextSubmission];
    mNextSubmission = (mNextSubmission + 1) % mSubmissions.size();
    if (s.pending) {
        waitSerial(s.serial);
    }
    return &s;
}

bool VulkanDecoder::createBitstreamBuffer(Submission& s, VkDeviceSize size) {
    const DeviceFunctions& vk = mContext->vk();
    VkDevice dev = mContext->device();
    destroyBitstreamBuffer(s);
    VkBufferCreateInfo info{};
    info.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO;
    info.pNext = &mProfileList;
    info.size = size;
    info.usage = VK_BUFFER_USAGE_VIDEO_DECODE_SRC_BIT_KHR;
    info.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
    if (vk.CreateBuffer(dev, &info, nullptr, &s.bitstream) != VK_SUCCESS) {
        s.bitstream = VK_NULL_HANDLE;
        return false;
    }
    VkMemoryRequirements reqs{};
    vk.GetBufferMemoryRequirements(dev, s.bitstream, &reqs);
    uint32_t type = mContext->memoryType(
            reqs.memoryTypeBits,
            VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT);
    VkMemoryAllocateInfo alloc{};
    alloc.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
    alloc.allocationSize = reqs.size;
    alloc.memoryTypeIndex = type;
    if (type == UINT32_MAX ||
        vk.AllocateMemory(dev, &alloc, nullptr, &s.bitstreamMemory) != VK_SUCCESS) {
        s.bitstreamMemory = VK_NULL_HANDLE;
        destroyBitstreamBuffer(s);
        return false;
    }
    if (vk.BindBufferMemory(dev, s.bitstream, s.bitstreamMemory, 0) != VK_SUCCESS ||
        vk.MapMemory(dev, s.bitstreamMemory, 0, VK_WHOLE_SIZE, 0, &s.mapped) != VK_SUCCESS) {
        s.mapped = nullptr;
        destroyBitstreamBuffer(s);
        return false;
    }
    s.capacity = size;
    return true;
}

void VulkanDecoder::destroyBitstreamBuffer(Submission& s) {
    const DeviceFunctions& vk = mContext->vk();
    VkDevice dev = mContext->device();
    if (s.pending) {
        waitSerial(s.serial);
    }
    if (s.mapped) {
        vk.UnmapMemory(dev, s.bitstreamMemory);
        s.mapped = nullptr;
    }
    if (s.bitstream != VK_NULL_HANDLE) {
        vk.DestroyBuffer(dev, s.bitstream, nullptr);
        s.bitstream = VK_NULL_HANDLE;
    }
    if (s.bitstreamMemory != VK_NULL_HANDLE) {
        vk.FreeMemory(dev, s.bitstreamMemory, nullptr);
        s.bitstreamMemory = VK_NULL_HANDLE;
    }
    s.capacity = 0;
}

bool VulkanDecoder::createSession(const StreamFormat& format, const ProfileCapabilities& caps) {
    const DeviceFunctions& vk = mContext->vk();
    VkDevice dev = mContext->device();

    VkVideoSessionCreateInfoKHR info{};
    info.sType = VK_STRUCTURE_TYPE_VIDEO_SESSION_CREATE_INFO_KHR;
    info.queueFamilyIndex = mContext->queueFamily();
    info.pVideoProfile = &mProfile;
    info.pictureFormat = caps.outputFormat;
    info.maxCodedExtent = { format.codedWidth, format.codedHeight };
    info.referencePictureFormat = caps.dpbFormat;
    info.maxDpbSlots = format.dpbSlots;
    info.maxActiveReferencePictures = format.maxActiveReferences;
    info.pStdHeaderVersion = &caps.caps.stdHeaderVersion;
    VkResult res = vk.CreateVideoSessionKHR(dev, &info, nullptr, &mSession);
    if (res != VK_SUCCESS) {
        ALOGE("vkCreateVideoSessionKHR %ux%u failed (%d)", format.codedWidth, format.codedHeight,
              res);
        mSession = VK_NULL_HANDLE;
        return false;
    }

    uint32_t count = 0;
    vk.GetVideoSessionMemoryRequirementsKHR(dev, mSession, &count, nullptr);
    std::vector<VkVideoSessionMemoryRequirementsKHR> reqs(count);
    for (auto& r : reqs) {
        r.sType = VK_STRUCTURE_TYPE_VIDEO_SESSION_MEMORY_REQUIREMENTS_KHR;
    }
    vk.GetVideoSessionMemoryRequirementsKHR(dev, mSession, &count, reqs.data());
    std::vector<VkBindVideoSessionMemoryInfoKHR> binds;
    for (const auto& r : reqs) {
        uint32_t type = mContext->memoryType(r.memoryRequirements.memoryTypeBits,
                                             VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
        if (type == UINT32_MAX) {
            type = mContext->memoryType(r.memoryRequirements.memoryTypeBits, 0);
        }
        VkMemoryAllocateInfo alloc{};
        alloc.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
        alloc.allocationSize = r.memoryRequirements.size;
        alloc.memoryTypeIndex = type;
        VkDeviceMemory memory = VK_NULL_HANDLE;
        if (type == UINT32_MAX || vk.AllocateMemory(dev, &alloc, nullptr, &memory) != VK_SUCCESS) {
            ALOGE("No memory for the video session");
            return false;
        }
        mSessionMemory.push_back(memory);
        VkBindVideoSessionMemoryInfoKHR bind{};
        bind.sType = VK_STRUCTURE_TYPE_BIND_VIDEO_SESSION_MEMORY_INFO_KHR;
        bind.memoryBindIndex = r.memoryBindIndex;
        bind.memory = memory;
        bind.memorySize = r.memoryRequirements.size;
        binds.push_back(bind);
    }
    if (!binds.empty() &&
        vk.BindVideoSessionMemoryKHR(dev, mSession, static_cast<uint32_t>(binds.size()),
                                     binds.data()) != VK_SUCCESS) {
        ALOGE("vkBindVideoSessionMemoryKHR failed");
        return false;
    }

    // Reference pictures: one array layer per slot, never shown.
    VkImageCreateInfo image{};
    image.sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO;
    image.pNext = &mProfileList;
    image.imageType = VK_IMAGE_TYPE_2D;
    image.format = caps.dpbFormat;
    image.extent = { format.codedWidth, format.codedHeight, 1 };
    image.mipLevels = 1;
    image.arrayLayers = format.dpbSlots;
    image.samples = VK_SAMPLE_COUNT_1_BIT;
    image.tiling = VK_IMAGE_TILING_OPTIMAL;
    image.usage = VK_IMAGE_USAGE_VIDEO_DECODE_DPB_BIT_KHR;
    image.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
    image.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;
    if (vk.CreateImage(dev, &image, nullptr, &mDpbImage) != VK_SUCCESS) {
        mDpbImage = VK_NULL_HANDLE;
        ALOGE("No reference picture image");
        return false;
    }
    VkMemoryRequirements imageReqs{};
    vk.GetImageMemoryRequirements(dev, mDpbImage, &imageReqs);
    VkMemoryAllocateInfo alloc{};
    alloc.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
    alloc.allocationSize = imageReqs.size;
    alloc.memoryTypeIndex =
            mContext->memoryType(imageReqs.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
    if (alloc.memoryTypeIndex == UINT32_MAX ||
        vk.AllocateMemory(dev, &alloc, nullptr, &mDpbMemory) != VK_SUCCESS) {
        mDpbMemory = VK_NULL_HANDLE;
        ALOGE("No memory for reference pictures");
        return false;
    }
    if (vk.BindImageMemory(dev, mDpbImage, mDpbMemory, 0) != VK_SUCCESS) {
        return false;
    }
    VkImageViewCreateInfo view{};
    view.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO;
    view.image = mDpbImage;
    view.viewType = VK_IMAGE_VIEW_TYPE_2D_ARRAY;
    view.format = caps.dpbFormat;
    view.subresourceRange = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, format.dpbSlots };
    if (vk.CreateImageView(dev, &view, nullptr, &mDpbView) != VK_SUCCESS) {
        mDpbView = VK_NULL_HANDLE;
        return false;
    }
    mDpbUndefined = true;
    mNeedReset = true;
    return true;
}

bool VulkanDecoder::setFormat(const StreamFormat& format) {
    VkVideoProfileInfoKHR profile =
            videoProfile(format.operation, format.bitDepth, format.profileInfo);
    ProfileCapabilities caps;
    if (!mContext->profileCapabilities(profile, &caps)) {
        ALOGE("The GPU does not decode this profile (%u, %u-bit)", format.profileIdc,
              format.bitDepth);
        return false;
    }
    if (format.codedWidth < caps.caps.minCodedExtent.width ||
        format.codedHeight < caps.caps.minCodedExtent.height ||
        format.codedWidth > caps.caps.maxCodedExtent.width ||
        format.codedHeight > caps.caps.maxCodedExtent.height ||
        format.dpbSlots > caps.caps.maxDpbSlots ||
        format.maxActiveReferences > caps.caps.maxActiveReferencePictures) {
        ALOGE("%ux%u with %u references is beyond the GPU's decoder", format.codedWidth,
              format.codedHeight, format.maxActiveReferences);
        return false;
    }

    const bool sameSession = mSession != VK_NULL_HANDLE && format.sessionEquals(mFormat);
    if (!sameSession) {
        waitAll();
        destroySession();
        evictOutputs(true);
        size_t profileSize = 0;
        switch (format.operation) {
            case VK_VIDEO_CODEC_OPERATION_DECODE_H264_BIT_KHR:
                profileSize = sizeof(VkVideoDecodeH264ProfileInfoKHR);
                break;
            case VK_VIDEO_CODEC_OPERATION_DECODE_H265_BIT_KHR:
                profileSize = sizeof(VkVideoDecodeH265ProfileInfoKHR);
                break;
            case VK_VIDEO_CODEC_OPERATION_DECODE_VP9_BIT_KHR:
                profileSize = sizeof(VkVideoDecodeVP9ProfileInfoKHR);
                break;
            case VK_VIDEO_CODEC_OPERATION_DECODE_AV1_BIT_KHR:
                profileSize = sizeof(VkVideoDecodeAV1ProfileInfoKHR);
                break;
            default:
                return false;
        }
        std::memcpy(&mCodecProfile, format.profileInfo, profileSize);
        mProfile = videoProfile(format.operation, format.bitDepth, &mCodecProfile);
        mProfileList = {};
        mProfileList.sType = VK_STRUCTURE_TYPE_VIDEO_PROFILE_LIST_INFO_KHR;
        mProfileList.profileCount = 1;
        mProfileList.pProfiles = &mProfile;
        mCaps = caps;
        if (!createSession(format, caps)) {
            destroySession();
            return false;
        }
        const uint32_t align = outputAlignment(format.operation);
        mBlockWidth = alignUp(format.codedWidth, align);
        mBlockHeight = alignUp(format.codedHeight, align);
        ALOGI("Decoding %ux%u (%ux%u shown), %u reference slots, %u reordered",
              format.codedWidth, format.codedHeight, format.displayWidth, format.displayHeight,
              format.dpbSlots, format.reorderDepth);
    }
    if (format.reorderDepth + 1 != mDecIntf->outputDelay()) {
        mDecIntf->setOutputDelay(format.reorderDepth + 1);
        mDelayChanged = true;
    }
    mDecIntf->setCodedColorAspects(format.colorAspects);
    mFormat = format;
    return true;
}

bool VulkanDecoder::setParameters(const void* info) {
    if (mSession == VK_NULL_HANDLE) {
        return false;
    }
    VkVideoSessionParametersCreateInfoKHR create{};
    create.sType = VK_STRUCTURE_TYPE_VIDEO_SESSION_PARAMETERS_CREATE_INFO_KHR;
    create.pNext = info;
    create.videoSession = mSession;
    VkVideoSessionParametersKHR parameters = VK_NULL_HANDLE;
    VkResult res = mContext->vk().CreateVideoSessionParametersKHR(mContext->device(), &create,
                                                                  nullptr, &parameters);
    if (res != VK_SUCCESS) {
        ALOGE("vkCreateVideoSessionParametersKHR failed (%d)", res);
        return false;
    }
    if (mParameters != VK_NULL_HANDLE) {
        // Decodes in flight still read the old headers.
        waitAll();
        mContext->vk().DestroyVideoSessionParametersKHR(mContext->device(), mParameters, nullptr);
    }
    mParameters = parameters;
    return true;
}

std::shared_ptr<C2GraphicBlock> VulkanDecoder::fetchBlock() {
    const uint32_t format = mFormat.bitDepth > 8 ? HAL_PIXEL_FORMAT_YCBCR_P010
                                                 : HAL_PIXEL_FORMAT_YCBCR_420_888;
    uint64_t consumer = 0;
    if (mPool->getAllocatorId() == android::C2PlatformAllocatorStore::GRALLOC) {
        // ByteBuffer mode: the framework reads the picture back for the app.
        consumer = C2MemoryUsage::CPU_READ;
    }
    C2MemoryUsage usage(consumer,
                        android::C2AndroidMemoryUsage::HW_CODEC_WRITE | kGrallocVideoDecoder);
    std::shared_ptr<C2GraphicBlock> block;
    c2_status_t err = C2_BLOCKING;
    for (int tries = 0; tries < 500 && (err == C2_BLOCKING || err == C2_TIMED_OUT); ++tries) {
        err = mPool->fetchGraphicBlock(mBlockWidth, mBlockHeight, format, usage, &block);
        if (err == C2_BLOCKING || err == C2_TIMED_OUT) {
            std::this_thread::sleep_for(std::chrono::milliseconds(2));
        }
    }
    if (err != C2_OK || !block) {
        ALOGE("fetchGraphicBlock(%ux%u, 0x%x) failed: %d", mBlockWidth, mBlockHeight, format, err);
        return nullptr;
    }
    return block;
}

VulkanDecoder::OutputImage* VulkanDecoder::importOutput(
        const std::shared_ptr<C2GraphicBlock>& block) {
    native_handle_t* raw = android::UnwrapNativeCodec2GrallocHandle(block->handle());
    if (!raw) {
        ALOGE("Output block has no gralloc handle");
        return nullptr;
    }
    struct HandleDeleter {
        void operator()(native_handle_t* h) const { native_handle_delete(h); }
    };
    std::unique_ptr<native_handle_t, HandleDeleter> rawOwner(raw);
    if (raw->numFds < 1) {
        return nullptr;
    }
    const int fd = raw->data[0];
    struct stat st{};
    if (fstat(fd, &st) != 0) {
        return nullptr;
    }
    OutputKey key{ st.st_dev, st.st_ino, block->width(), block->height() };
    auto it = mOutputs.find(key);
    if (it != mOutputs.end()) {
        it->second.lastUse = mSerial + 1;
        return &it->second;
    }

    // The buffer's plane layout, as the allocator made it.
    android::GraphicBufferMapper& mapper = android::GraphicBufferMapper::get();
    buffer_handle_t imported = nullptr;
    if (mapper.importBufferNoValidate(raw, &imported) != android::OK) {
        ALOGE("Cannot import the output buffer into the mapper");
        return nullptr;
    }
    std::vector<android::ui::PlaneLayout> planes;
    uint64_t modifier = kDrmFormatModInvalid;
    android::status_t layoutErr = mapper.getPlaneLayouts(imported, &planes);
    if (mapper.getPixelFormatModifier(imported, &modifier) != android::OK) {
        modifier = kDrmFormatModInvalid;
    }
    mapper.freeBuffer(imported);
    if (layoutErr != android::OK || planes.size() != 2) {
        ALOGE("Output buffer is not a two-plane YUV buffer (%zu planes)", planes.size());
        return nullptr;
    }
    if (modifier == kDrmFormatModInvalid) {
        modifier = kDrmFormatModLinear;
    }

    const DeviceFunctions& vk = mContext->vk();
    VkDevice dev = mContext->device();
    VkSubresourceLayout layouts[2] = {};
    for (size_t i = 0; i < 2; ++i) {
        layouts[i].offset = static_cast<VkDeviceSize>(planes[i].offsetInBytes);
        layouts[i].rowPitch = static_cast<VkDeviceSize>(planes[i].strideInBytes);
    }
    VkImageDrmFormatModifierExplicitCreateInfoEXT explicitModifier{};
    explicitModifier.sType = VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_EXPLICIT_CREATE_INFO_EXT;
    explicitModifier.pNext = &mProfileList;
    explicitModifier.drmFormatModifier = modifier;
    explicitModifier.drmFormatModifierPlaneCount = 2;
    explicitModifier.pPlaneLayouts = layouts;
    VkExternalMemoryImageCreateInfo external{};
    external.sType = VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO;
    external.pNext = &explicitModifier;
    external.handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
    VkImageCreateInfo info{};
    info.sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO;
    info.pNext = &external;
    info.imageType = VK_IMAGE_TYPE_2D;
    info.format = mCaps.outputFormat;
    info.extent = { block->width(), block->height(), 1 };
    info.mipLevels = 1;
    info.arrayLayers = 1;
    info.samples = VK_SAMPLE_COUNT_1_BIT;
    info.tiling = VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT;
    info.usage = VK_IMAGE_USAGE_VIDEO_DECODE_DST_BIT_KHR;
    info.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
    info.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;

    OutputImage out;
    VkResult res = vk.CreateImage(dev, &info, nullptr, &out.image);
    if (res != VK_SUCCESS) {
        ALOGE("Cannot wrap the %ux%u output buffer (stride %" PRIu64 ", modifier 0x%" PRIx64
              "): %d",
              block->width(), block->height(), static_cast<uint64_t>(layouts[0].rowPitch),
              modifier, res);
        return nullptr;
    }
    VkMemoryRequirements reqs{};
    vk.GetImageMemoryRequirements(dev, out.image, &reqs);
    const off_t bufferSize = lseek(fd, 0, SEEK_END);
    lseek(fd, 0, SEEK_SET);
    if (bufferSize > 0 && static_cast<VkDeviceSize>(bufferSize) < reqs.size) {
        ALOGE("Output buffer holds %lld bytes, the decoder writes %" PRIu64,
              static_cast<long long>(bufferSize), static_cast<uint64_t>(reqs.size));
        vk.DestroyImage(dev, out.image, nullptr);
        return nullptr;
    }
    VkMemoryFdPropertiesKHR fdProps{};
    fdProps.sType = VK_STRUCTURE_TYPE_MEMORY_FD_PROPERTIES_KHR;
    vk.GetMemoryFdPropertiesKHR(dev, VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT, fd,
                                &fdProps);
    uint32_t type = mContext->memoryType(reqs.memoryTypeBits & fdProps.memoryTypeBits, 0);
    int importFd = dup(fd);
    VkMemoryDedicatedAllocateInfo dedicated{};
    dedicated.sType = VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO;
    dedicated.image = out.image;
    VkImportMemoryFdInfoKHR import{};
    import.sType = VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR;
    import.pNext = &dedicated;
    import.handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
    import.fd = importFd;
    VkMemoryAllocateInfo alloc{};
    alloc.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
    alloc.pNext = &import;
    alloc.allocationSize = bufferSize > 0 ? static_cast<VkDeviceSize>(bufferSize) : reqs.size;
    alloc.memoryTypeIndex = type;
    if (importFd < 0 || type == UINT32_MAX ||
        vk.AllocateMemory(dev, &alloc, nullptr, &out.memory) != VK_SUCCESS) {
        // The driver owns the descriptor only once the import succeeded.
        if (importFd >= 0) {
            close(importFd);
        }
        ALOGE("Cannot import the output buffer's DMA-BUF");
        vk.DestroyImage(dev, out.image, nullptr);
        return nullptr;
    }
    if (vk.BindImageMemory(dev, out.image, out.memory, 0) != VK_SUCCESS) {
        vk.DestroyImage(dev, out.image, nullptr);
        vk.FreeMemory(dev, out.memory, nullptr);
        return nullptr;
    }
    VkImageViewCreateInfo view{};
    view.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO;
    view.image = out.image;
    view.viewType = VK_IMAGE_VIEW_TYPE_2D;
    view.format = mCaps.outputFormat;
    view.subresourceRange = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 };
    if (vk.CreateImageView(dev, &view, nullptr, &out.view) != VK_SUCCESS) {
        vk.DestroyImage(dev, out.image, nullptr);
        vk.FreeMemory(dev, out.memory, nullptr);
        return nullptr;
    }
    out.lastUse = mSerial + 1;
    evictOutputs(false);
    auto inserted = mOutputs.emplace(key, out);
    ALOGV("Imported output buffer %zu (%ux%u, stride %" PRIu64 ")", mOutputs.size(),
          block->width(), block->height(), static_cast<uint64_t>(layouts[0].rowPitch));
    return &inserted.first->second;
}

void VulkanDecoder::evictOutputs(bool all) {
    const DeviceFunctions& vk = mContext->vk();
    VkDevice dev = mContext->device();
    auto destroy = [&](OutputImage& out) {
        vk.DestroyImageView(dev, out.view, nullptr);
        vk.DestroyImage(dev, out.image, nullptr);
        vk.FreeMemory(dev, out.memory, nullptr);
    };
    if (all) {
        waitAll();
        for (auto& entry : mOutputs) {
            destroy(entry.second);
        }
        mOutputs.clear();
        return;
    }
    // Buffers the pool stopped handing out (a new surface, a resize) keep
    // their memory alive through the import: drop the least recently used.
    while (mOutputs.size() >= kMaxOutputs) {
        auto oldest = mOutputs.begin();
        for (auto it = mOutputs.begin(); it != mOutputs.end(); ++it) {
            if (it->second.lastUse < oldest->second.lastUse) {
                oldest = it;
            }
        }
        waitSerial(oldest->second.lastUse);
        destroy(oldest->second);
        mOutputs.erase(oldest);
    }
}

PictureId VulkanDecoder::decode(const DecodeRequest& request) {
    // VP9 has no session parameters: its frame headers carry everything.
    const bool needsParameters =
            mProfile.videoCodecOperation != VK_VIDEO_CODEC_OPERATION_DECODE_VP9_BIT_KHR;
    if (mSession == VK_NULL_HANDLE || (needsParameters && mParameters == VK_NULL_HANDLE)) {
        ALOGE("Picture before its sequence header");
        return kNoPicture;
    }
    std::shared_ptr<C2GraphicBlock> block = fetchBlock();
    if (!block) {
        return kNoPicture;
    }
    OutputImage* out = importOutput(block);
    if (!out) {
        return kNoPicture;
    }
    Submission* s = nextSubmission();
    const VkDeviceSize size =
            alignUp(static_cast<VkDeviceSize>(request.bitstreamSize),
                    std::max<VkDeviceSize>(mCaps.caps.minBitstreamBufferSizeAlignment, 1));
    if (size > s->capacity) {
        if (!createBitstreamBuffer(*s, std::max(size * 2, kMinBitstreamSize))) {
            ALOGE("No bitstream buffer of %" PRIu64 " bytes", static_cast<uint64_t>(size));
            return kNoPicture;
        }
    }
    // The compressed picture is the one copy: Codec2's input block is not
    // a buffer the video queue can read.
    std::memcpy(s->mapped, request.bitstream, request.bitstreamSize);
    std::memset(static_cast<uint8_t*>(s->mapped) + request.bitstreamSize, 0,
                size - request.bitstreamSize);

    const DeviceFunctions& vk = mContext->vk();
    vk.ResetCommandBuffer(s->cmd, 0);
    VkCommandBufferBeginInfo begin{};
    begin.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO;
    begin.flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT;
    vk.BeginCommandBuffer(s->cmd, &begin);

    // Earlier decodes wrote the references this one reads.
    VkMemoryBarrier2 dpbBarrier{};
    dpbBarrier.sType = VK_STRUCTURE_TYPE_MEMORY_BARRIER_2;
    dpbBarrier.srcStageMask = VK_PIPELINE_STAGE_2_VIDEO_DECODE_BIT_KHR;
    dpbBarrier.srcAccessMask = VK_ACCESS_2_VIDEO_DECODE_WRITE_BIT_KHR;
    dpbBarrier.dstStageMask = VK_PIPELINE_STAGE_2_VIDEO_DECODE_BIT_KHR;
    dpbBarrier.dstAccessMask =
            VK_ACCESS_2_VIDEO_DECODE_READ_BIT_KHR | VK_ACCESS_2_VIDEO_DECODE_WRITE_BIT_KHR;
    VkImageMemoryBarrier2 imageBarriers[2] = {};
    uint32_t imageBarrierCount = 0;
    // The output buffer comes from the compositor or the app: take it over,
    // dropping its old contents.
    VkImageMemoryBarrier2& acquire = imageBarriers[imageBarrierCount++];
    acquire.sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2;
    acquire.srcStageMask = VK_PIPELINE_STAGE_2_NONE;
    acquire.dstStageMask = VK_PIPELINE_STAGE_2_VIDEO_DECODE_BIT_KHR;
    acquire.dstAccessMask = VK_ACCESS_2_VIDEO_DECODE_WRITE_BIT_KHR;
    acquire.oldLayout = VK_IMAGE_LAYOUT_UNDEFINED;
    acquire.newLayout = VK_IMAGE_LAYOUT_VIDEO_DECODE_DST_KHR;
    acquire.srcQueueFamilyIndex = mContext->foreignQueueFamily();
    acquire.dstQueueFamilyIndex = mContext->queueFamily();
    acquire.image = out->image;
    acquire.subresourceRange = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 };
    if (mDpbUndefined) {
        VkImageMemoryBarrier2& dpb = imageBarriers[imageBarrierCount++];
        dpb.sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2;
        dpb.srcStageMask = VK_PIPELINE_STAGE_2_NONE;
        dpb.dstStageMask = VK_PIPELINE_STAGE_2_VIDEO_DECODE_BIT_KHR;
        dpb.dstAccessMask =
                VK_ACCESS_2_VIDEO_DECODE_READ_BIT_KHR | VK_ACCESS_2_VIDEO_DECODE_WRITE_BIT_KHR;
        dpb.oldLayout = VK_IMAGE_LAYOUT_UNDEFINED;
        dpb.newLayout = VK_IMAGE_LAYOUT_VIDEO_DECODE_DPB_KHR;
        dpb.srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
        dpb.dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
        dpb.image = mDpbImage;
        dpb.subresourceRange = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, mFormat.dpbSlots };
        mDpbUndefined = false;
    }
    VkDependencyInfo dependency{};
    dependency.sType = VK_STRUCTURE_TYPE_DEPENDENCY_INFO;
    dependency.memoryBarrierCount = 1;
    dependency.pMemoryBarriers = &dpbBarrier;
    dependency.imageMemoryBarrierCount = imageBarrierCount;
    dependency.pImageMemoryBarriers = imageBarriers;
    vk.CmdPipelineBarrier2(s->cmd, &dependency);

    const VkExtent2D coded = { mFormat.codedWidth, mFormat.codedHeight };
    auto dpbResource = [&](int32_t slot) {
        VkVideoPictureResourceInfoKHR res{};
        res.sType = VK_STRUCTURE_TYPE_VIDEO_PICTURE_RESOURCE_INFO_KHR;
        res.codedExtent = coded;
        res.baseArrayLayer = static_cast<uint32_t>(slot);
        res.imageViewBinding = mDpbView;
        return res;
    };
    const size_t refCount = request.references.size();
    std::vector<VkVideoPictureResourceInfoKHR> resources(refCount + 1);
    std::vector<VkVideoReferenceSlotInfoKHR> beginSlots(refCount + 1);
    std::vector<VkVideoReferenceSlotInfoKHR> decodeSlots(refCount);
    for (size_t i = 0; i < refCount; ++i) {
        resources[i] = dpbResource(request.references[i].slot);
        beginSlots[i] = {};
        beginSlots[i].sType = VK_STRUCTURE_TYPE_VIDEO_REFERENCE_SLOT_INFO_KHR;
        beginSlots[i].slotIndex = request.references[i].slot;
        beginSlots[i].pPictureResource = &resources[i];
        decodeSlots[i] = beginSlots[i];
        decodeSlots[i].pNext = request.references[i].slotInfo;
    }
    uint32_t beginSlotCount = static_cast<uint32_t>(refCount);
    VkVideoReferenceSlotInfoKHR setupSlot{};
    if (request.setupSlot >= 0) {
        resources[refCount] = dpbResource(request.setupSlot);
        // The picture being decoded joins the bound slots without a slot of
        // its own until the decode activates it.
        VkVideoReferenceSlotInfoKHR& bound = beginSlots[refCount];
        bound = {};
        bound.sType = VK_STRUCTURE_TYPE_VIDEO_REFERENCE_SLOT_INFO_KHR;
        bound.slotIndex = -1;
        bound.pPictureResource = &resources[refCount];
        ++beginSlotCount;
        setupSlot.sType = VK_STRUCTURE_TYPE_VIDEO_REFERENCE_SLOT_INFO_KHR;
        setupSlot.pNext = request.setupSlotInfo;
        setupSlot.slotIndex = request.setupSlot;
        setupSlot.pPictureResource = &resources[refCount];
    }

    VkVideoBeginCodingInfoKHR beginCoding{};
    beginCoding.sType = VK_STRUCTURE_TYPE_VIDEO_BEGIN_CODING_INFO_KHR;
    beginCoding.videoSession = mSession;
    beginCoding.videoSessionParameters = mParameters;
    beginCoding.referenceSlotCount = beginSlotCount;
    beginCoding.pReferenceSlots = beginSlots.data();
    vk.CmdBeginVideoCodingKHR(s->cmd, &beginCoding);
    if (mNeedReset) {
        VkVideoCodingControlInfoKHR control{};
        control.sType = VK_STRUCTURE_TYPE_VIDEO_CODING_CONTROL_INFO_KHR;
        control.flags = VK_VIDEO_CODING_CONTROL_RESET_BIT_KHR;
        vk.CmdControlVideoCodingKHR(s->cmd, &control);
        mNeedReset = false;
    }

    VkVideoDecodeInfoKHR decodeInfo{};
    decodeInfo.sType = VK_STRUCTURE_TYPE_VIDEO_DECODE_INFO_KHR;
    decodeInfo.pNext = request.pictureInfo;
    decodeInfo.srcBuffer = s->bitstream;
    decodeInfo.srcBufferOffset = 0;
    decodeInfo.srcBufferRange = size;
    decodeInfo.dstPictureResource.sType = VK_STRUCTURE_TYPE_VIDEO_PICTURE_RESOURCE_INFO_KHR;
    decodeInfo.dstPictureResource.codedExtent = coded;
    decodeInfo.dstPictureResource.imageViewBinding = out->view;
    decodeInfo.pSetupReferenceSlot = request.setupSlot >= 0 ? &setupSlot : nullptr;
    decodeInfo.referenceSlotCount = static_cast<uint32_t>(refCount);
    decodeInfo.pReferenceSlots = decodeSlots.data();
    vk.CmdDecodeVideoKHR(s->cmd, &decodeInfo);

    VkVideoEndCodingInfoKHR endCoding{};
    endCoding.sType = VK_STRUCTURE_TYPE_VIDEO_END_CODING_INFO_KHR;
    vk.CmdEndVideoCodingKHR(s->cmd, &endCoding);

    // Hand the picture back to its consumers.
    VkImageMemoryBarrier2 release{};
    release.sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2;
    release.srcStageMask = VK_PIPELINE_STAGE_2_VIDEO_DECODE_BIT_KHR;
    release.srcAccessMask = VK_ACCESS_2_VIDEO_DECODE_WRITE_BIT_KHR;
    release.dstStageMask = VK_PIPELINE_STAGE_2_NONE;
    release.oldLayout = VK_IMAGE_LAYOUT_VIDEO_DECODE_DST_KHR;
    release.newLayout = VK_IMAGE_LAYOUT_GENERAL;
    release.srcQueueFamilyIndex = mContext->queueFamily();
    release.dstQueueFamilyIndex = mContext->foreignQueueFamily();
    release.image = out->image;
    release.subresourceRange = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 };
    VkDependencyInfo releaseDependency{};
    releaseDependency.sType = VK_STRUCTURE_TYPE_DEPENDENCY_INFO;
    releaseDependency.imageMemoryBarrierCount = 1;
    releaseDependency.pImageMemoryBarriers = &release;
    vk.CmdPipelineBarrier2(s->cmd, &releaseDependency);

    if (vk.EndCommandBuffer(s->cmd) != VK_SUCCESS) {
        ALOGE("Recording the decode failed");
        return kNoPicture;
    }
    vk.ResetFences(mContext->device(), 1, &s->fence);
    VkCommandBufferSubmitInfo cmdInfo{};
    cmdInfo.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_SUBMIT_INFO;
    cmdInfo.commandBuffer = s->cmd;
    VkSubmitInfo2 submit{};
    submit.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO_2;
    submit.commandBufferInfoCount = 1;
    submit.pCommandBufferInfos = &cmdInfo;
    VkResult res = mContext->submit(submit, s->fence);
    if (res != VK_SUCCESS) {
        ALOGE("Submitting the decode failed (%d)", res);
        return kNoPicture;
    }
    s->serial = ++mSerial;
    s->pending = true;
    out->lastUse = s->serial;

    const PictureId id = mNextPicture++;
    if (mNextPicture == kNoPicture) {
        mNextPicture = 0;
    }
    Picture& picture = mPictures[id];
    picture.block = std::move(block);
    picture.serial = s->serial;
    picture.crop = C2Rect(mFormat.displayWidth, mFormat.displayHeight)
                           .at(mFormat.cropLeft, mFormat.cropTop);
    return id;
}

void VulkanDecoder::finishWork(uint64_t frameIndex,
                               const std::function<void(const std::unique_ptr<C2Work>&)>& fill) {
    if (mCurrentWork && *mCurrentWork &&
        (*mCurrentWork)->input.ordinal.frameIndex.peeku() == frameIndex &&
        (*mCurrentWork)->workletsProcessed == 0u) {
        fill(*mCurrentWork);
        return;
    }
    if (!finishPending(frameIndex, fill)) {
        ALOGV("Frame %" PRIu64 " has no pending work (flushed)", frameIndex);
    }
}

void VulkanDecoder::output(PictureId id, uint64_t frameIndex) {
    auto it = mPictures.find(id);
    if (it == mPictures.end()) {
        return;
    }
    Picture picture = std::move(it->second);
    mPictures.erase(it);
    waitSerial(picture.serial);

    const uint32_t width = picture.crop.width;
    const uint32_t height = picture.crop.height;
    const bool sizeChanged = width != mReportedWidth || height != mReportedHeight;
    if (sizeChanged) {
        mReportedWidth = width;
        mReportedHeight = height;
        mDecIntf->setPictureSize(width, height);
    }
    const bool delayChanged = mDelayChanged;
    mDelayChanged = false;
    const uint32_t delay = mDecIntf->outputDelay();

    std::shared_ptr<C2Buffer> buffer = createGraphicBuffer(picture.block, picture.crop);
    if (auto aspects = mDecIntf->colorAspects()) {
        buffer->setInfo(aspects);
    }
    finishWork(frameIndex, [&](const std::unique_ptr<C2Work>& w) {
        auto& worklet = w->worklets.front();
        worklet->output.flags = static_cast<C2FrameData::flags_t>(
                w->input.flags & C2FrameData::FLAG_END_OF_STREAM);
        worklet->output.ordinal = w->input.ordinal;
        worklet->output.buffers.clear();
        worklet->output.buffers.push_back(buffer);
        if (sizeChanged) {
            worklet->output.configUpdate.push_back(
                    std::make_unique<C2StreamPictureSizeInfo::output>(0u, width, height));
        }
        if (delayChanged) {
            worklet->output.configUpdate.push_back(
                    std::make_unique<C2PortActualDelayTuning::output>(delay));
        }
        w->workletsProcessed = 1u;
        w->result = C2_OK;
    });
}

void VulkanDecoder::discard(PictureId id, uint64_t frameIndex) {
    mPictures.erase(id);
    finishWork(frameIndex, [](const std::unique_ptr<C2Work>& w) {
        auto& worklet = w->worklets.front();
        worklet->output.flags = C2FrameData::FLAG_DROP_FRAME;
        worklet->output.ordinal = w->input.ordinal;
        worklet->output.buffers.clear();
        w->workletsProcessed = 1u;
        w->result = C2_OK;
    });
}

void VulkanDecoder::process(const std::unique_ptr<C2Work>& work,
                            const std::shared_ptr<C2BlockPool>& pool) {
    auto& worklet = work->worklets.front();
    work->result = C2_OK;
    work->workletsProcessed = 0u;
    worklet->output.flags = static_cast<C2FrameData::flags_t>(0);
    worklet->output.ordinal = work->input.ordinal;
    worklet->output.buffers.clear();

    if (mError || !mCodec) {
        work->result = C2_CORRUPTED;
        work->workletsProcessed = 1u;
        return;
    }

    const bool eos = (work->input.flags & C2FrameData::FLAG_END_OF_STREAM) != 0;
    const bool config = (work->input.flags & C2FrameData::FLAG_CODEC_CONFIG) != 0;
    const uint64_t frameIndex = work->input.ordinal.frameIndex.peeku();
    mCurrentWork = &work;
    mPool = pool;

    bool ok = true;
    if (!work->input.buffers.empty()) {
        const auto& blocks = work->input.buffers[0]->data().linearBlocks();
        if (!blocks.empty()) {
            C2ReadView view = blocks[0].map().get();
            if (view.error() == C2_OK && view.capacity() > 0) {
                ok = mCodec->decode(view.data(), view.capacity(), frameIndex, config, *this);
            }
        }
    }
    if (ok && eos) {
        mCodec->drain(*this);
    }
    if (!ok || mError) {
        ALOGE("Decoding frame %" PRIu64 " failed", frameIndex);
        mError = true;
        if (work->workletsProcessed == 0u) {
            work->result = C2_CORRUPTED;
            work->workletsProcessed = 1u;
        }
    } else if (work->workletsProcessed == 0u && !mCodec->holdsFrame(frameIndex)) {
        // Codec configuration, or a picture that is never shown.
        worklet->output.flags = static_cast<C2FrameData::flags_t>(
                work->input.flags & C2FrameData::FLAG_END_OF_STREAM);
        work->workletsProcessed = 1u;
    } else if (eos) {
        worklet->output.flags = static_cast<C2FrameData::flags_t>(
                worklet->output.flags | C2FrameData::FLAG_END_OF_STREAM);
    }
    mCurrentWork = nullptr;
}

c2_status_t VulkanDecoder::drain(drain_mode_t /*mode*/,
                                 const std::shared_ptr<C2BlockPool>& pool) {
    if (mCodec) {
        mPool = pool;
        mCodec->drain(*this);
    }
    return C2_OK;
}

}  // namespace droidloom::vkc2
