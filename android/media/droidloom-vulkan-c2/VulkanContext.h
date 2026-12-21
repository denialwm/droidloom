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
#include <mutex>

#include <vulkan/vulkan.h>

#include "DecoderInterface.h"

namespace droidloom::vkc2 {

using c2::DecoderCodec;

// Device functions the decoder calls, loaded through vkGetDeviceProcAddr so
// extension entry points come straight from the driver.
struct DeviceFunctions {
#define DROIDLOOM_VK_DEVICE_FUNCTIONS(X)       \
    X(DestroyDevice)                           \
    X(GetDeviceQueue)                          \
    X(DeviceWaitIdle)                          \
    X(QueueSubmit2)                            \
    X(CreateCommandPool)                       \
    X(DestroyCommandPool)                      \
    X(AllocateCommandBuffers)                  \
    X(BeginCommandBuffer)                      \
    X(EndCommandBuffer)                        \
    X(ResetCommandBuffer)                      \
    X(CmdPipelineBarrier2)                     \
    X(CreateFence)                             \
    X(DestroyFence)                            \
    X(ResetFences)                             \
    X(WaitForFences)                           \
    X(GetFenceStatus)                          \
    X(AllocateMemory)                          \
    X(FreeMemory)                              \
    X(MapMemory)                               \
    X(UnmapMemory)                             \
    X(CreateBuffer)                            \
    X(DestroyBuffer)                           \
    X(GetBufferMemoryRequirements)             \
    X(BindBufferMemory)                        \
    X(CreateImage)                             \
    X(DestroyImage)                            \
    X(GetImageMemoryRequirements)              \
    X(BindImageMemory)                         \
    X(CreateImageView)                         \
    X(DestroyImageView)                        \
    X(GetMemoryFdPropertiesKHR)                \
    X(CreateVideoSessionKHR)                   \
    X(DestroyVideoSessionKHR)                  \
    X(GetVideoSessionMemoryRequirementsKHR)    \
    X(BindVideoSessionMemoryKHR)               \
    X(CreateVideoSessionParametersKHR)         \
    X(DestroyVideoSessionParametersKHR)        \
    X(CmdBeginVideoCodingKHR)                  \
    X(CmdEndVideoCodingKHR)                    \
    X(CmdControlVideoCodingKHR)                \
    X(CmdDecodeVideoKHR)
#define DROIDLOOM_VK_DECLARE(name) PFN_vk##name name = nullptr;
    DROIDLOOM_VK_DEVICE_FUNCTIONS(DROIDLOOM_VK_DECLARE)
#undef DROIDLOOM_VK_DECLARE
};

// What the device decodes for one codec, from the profile the probe asked
// about (8-bit 4:2:0 in that codec's main profile).
struct CodecSupport {
    bool supported = false;
    VkExtent2D maxCodedExtent{};
    uint32_t maxDpbSlots = 0;
    uint32_t maxActiveReferences = 0;
};

// Capabilities of one video profile, as a session for it needs them.
struct ProfileCapabilities {
    VkVideoCapabilitiesKHR caps{};
    VkVideoDecodeCapabilitiesKHR decodeCaps{};
    // Output (decode destination) and reference picture formats.
    VkFormat outputFormat = VK_FORMAT_UNDEFINED;
    VkFormat dpbFormat = VK_FORMAT_UNDEFINED;
    VkImageCreateFlags dpbCreateFlags = 0;
};

// One Vulkan device with a video decode queue, shared by every decoder of
// the service. Holds nothing per stream.
class VulkanContext {
public:
    // Opens the native driver's first device that decodes video into
    // imported DMA-BUFs. Returns null when there is none, including under
    // the NVIDIA forwarding driver, which has no video queue.
    static std::shared_ptr<VulkanContext> create();
    ~VulkanContext();

    VulkanContext(const VulkanContext&) = delete;
    VulkanContext& operator=(const VulkanContext&) = delete;

    const CodecSupport& support(DecoderCodec codec) const {
        return mSupport[static_cast<size_t>(codec)];
    }

    // Capabilities and picture formats for `profile`. False when the device
    // cannot decode it with distinct output and reference pictures, or not
    // into a DRM format modifier image.
    bool profileCapabilities(const VkVideoProfileInfoKHR& profile,
                             ProfileCapabilities* out) const;

    // A memory type among `typeBits` with `properties`, or UINT32_MAX.
    uint32_t memoryType(uint32_t typeBits, VkMemoryPropertyFlags properties) const;

    VkResult submit(const VkSubmitInfo2& info, VkFence fence);

    VkDevice device() const { return mDevice; }
    uint32_t queueFamily() const { return mQueueFamily; }
    // The queue family that hands DMA-BUF images to and from other users.
    uint32_t foreignQueueFamily() const { return mForeignQueueFamily; }
    const DeviceFunctions& vk() const { return mFns; }

private:
    VulkanContext() = default;

    bool init();
    bool probeCodec(DecoderCodec codec);

    VkInstance mInstance = VK_NULL_HANDLE;
    VkPhysicalDevice mPhysicalDevice = VK_NULL_HANDLE;
    VkDevice mDevice = VK_NULL_HANDLE;
    VkQueue mQueue = VK_NULL_HANDLE;
    uint32_t mQueueFamily = UINT32_MAX;
    uint32_t mForeignQueueFamily = VK_QUEUE_FAMILY_EXTERNAL;
    VkVideoCodecOperationFlagsKHR mQueueOperations = 0;
    VkPhysicalDeviceMemoryProperties mMemoryProperties{};
    std::array<CodecSupport, 4> mSupport{};
    DeviceFunctions mFns;

    PFN_vkDestroyInstance mDestroyInstance = nullptr;
    PFN_vkGetPhysicalDeviceVideoCapabilitiesKHR mGetVideoCapabilities = nullptr;
    PFN_vkGetPhysicalDeviceVideoFormatPropertiesKHR mGetVideoFormatProperties = nullptr;
    PFN_vkGetPhysicalDeviceImageFormatProperties2 mGetImageFormatProperties2 = nullptr;

    std::mutex mQueueMutex;
};

// Fills `profile` for an 8-bit or 10-bit 4:2:0 picture; `codecProfile` is
// the codec's VkVideoDecode*ProfileInfoKHR.
VkVideoProfileInfoKHR videoProfile(VkVideoCodecOperationFlagBitsKHR operation, uint32_t bitDepth,
                                   const void* codecProfile);

}  // namespace droidloom::vkc2
