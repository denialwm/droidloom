/*
 * Copyright 2026 Denial OS / Droidloom Contributors
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 */

#define LOG_TAG "DroidloomVkVideo"

#include "VulkanContext.h"

#include <cstring>
#include <set>
#include <string>
#include <vector>

#include <cutils/properties.h>
#include <log/log.h>

namespace droidloom::vkc2 {

namespace {

// The NVIDIA forwarding driver: no video queue, and its client stops the
// process when the GPU server is not there.
constexpr const char* kForwardingDriver = "droidloom";

constexpr uint64_t kDrmFormatModLinear = 0;

const char* codecName(DecoderCodec codec) {
    switch (codec) {
        case DecoderCodec::AVC: return "H.264";
        case DecoderCodec::HEVC: return "H.265";
        case DecoderCodec::VP9: return "VP9";
        case DecoderCodec::AV1: return "AV1";
    }
    return "?";
}

VkVideoCodecOperationFlagBitsKHR codecOperation(DecoderCodec codec) {
    switch (codec) {
        case DecoderCodec::AVC: return VK_VIDEO_CODEC_OPERATION_DECODE_H264_BIT_KHR;
        case DecoderCodec::HEVC: return VK_VIDEO_CODEC_OPERATION_DECODE_H265_BIT_KHR;
        case DecoderCodec::VP9: return VK_VIDEO_CODEC_OPERATION_DECODE_VP9_BIT_KHR;
        case DecoderCodec::AV1: return VK_VIDEO_CODEC_OPERATION_DECODE_AV1_BIT_KHR;
    }
    return VK_VIDEO_CODEC_OPERATION_NONE_KHR;
}

const char* codecExtension(DecoderCodec codec) {
    switch (codec) {
        case DecoderCodec::AVC: return VK_KHR_VIDEO_DECODE_H264_EXTENSION_NAME;
        case DecoderCodec::HEVC: return VK_KHR_VIDEO_DECODE_H265_EXTENSION_NAME;
        case DecoderCodec::VP9: return VK_KHR_VIDEO_DECODE_VP9_EXTENSION_NAME;
        case DecoderCodec::AV1: return VK_KHR_VIDEO_DECODE_AV1_EXTENSION_NAME;
    }
    return "";
}

VkFormat outputFormatFor(uint32_t bitDepth) {
    return bitDepth > 8 ? VK_FORMAT_G10X6_B10X6R10X6_2PLANE_420_UNORM_3PACK16
                        : VK_FORMAT_G8_B8R8_2PLANE_420_UNORM;
}

}  // namespace

VkVideoProfileInfoKHR videoProfile(VkVideoCodecOperationFlagBitsKHR operation, uint32_t bitDepth,
                                   const void* codecProfile) {
    VkVideoProfileInfoKHR profile{};
    profile.sType = VK_STRUCTURE_TYPE_VIDEO_PROFILE_INFO_KHR;
    profile.pNext = codecProfile;
    profile.videoCodecOperation = operation;
    profile.chromaSubsampling = VK_VIDEO_CHROMA_SUBSAMPLING_420_BIT_KHR;
    const VkVideoComponentBitDepthFlagsKHR depth = bitDepth > 8
                                                           ? VK_VIDEO_COMPONENT_BIT_DEPTH_10_BIT_KHR
                                                           : VK_VIDEO_COMPONENT_BIT_DEPTH_8_BIT_KHR;
    profile.lumaBitDepth = depth;
    profile.chromaBitDepth = depth;
    return profile;
}

std::shared_ptr<VulkanContext> VulkanContext::create() {
    char driver[PROPERTY_VALUE_MAX] = {};
    property_get("ro.hardware.vulkan", driver, "");
    if (std::strcmp(driver, kForwardingDriver) == 0) {
        ALOGI("Vulkan forwarding driver: no hardware video decoding");
        return nullptr;
    }
    std::shared_ptr<VulkanContext> context(new VulkanContext());
    if (!context->init()) {
        return nullptr;
    }
    return context;
}

VulkanContext::~VulkanContext() {
    if (mDevice != VK_NULL_HANDLE) {
        mFns.DeviceWaitIdle(mDevice);
        mFns.DestroyDevice(mDevice, nullptr);
    }
    if (mInstance != VK_NULL_HANDLE && mDestroyInstance) {
        mDestroyInstance(mInstance, nullptr);
    }
}

bool VulkanContext::init() {
    VkApplicationInfo app{};
    app.sType = VK_STRUCTURE_TYPE_APPLICATION_INFO;
    app.pApplicationName = "droidloom-vulkan-c2";
    app.apiVersion = VK_API_VERSION_1_3;
    VkInstanceCreateInfo instanceInfo{};
    instanceInfo.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO;
    instanceInfo.pApplicationInfo = &app;
    VkResult res = vkCreateInstance(&instanceInfo, nullptr, &mInstance);
    if (res != VK_SUCCESS) {
        ALOGI("No Vulkan instance (%d): no hardware video decoding", res);
        mInstance = VK_NULL_HANDLE;
        return false;
    }
    auto gipa = vkGetInstanceProcAddr;
#define LOAD_INSTANCE(type, name) reinterpret_cast<type>(gipa(mInstance, name))
    mDestroyInstance = LOAD_INSTANCE(PFN_vkDestroyInstance, "vkDestroyInstance");
    auto enumerateDevices =
            LOAD_INSTANCE(PFN_vkEnumeratePhysicalDevices, "vkEnumeratePhysicalDevices");
    auto getProperties =
            LOAD_INSTANCE(PFN_vkGetPhysicalDeviceProperties, "vkGetPhysicalDeviceProperties");
    auto getQueueFamilies2 = LOAD_INSTANCE(PFN_vkGetPhysicalDeviceQueueFamilyProperties2,
                                           "vkGetPhysicalDeviceQueueFamilyProperties2");
    auto getMemoryProperties = LOAD_INSTANCE(PFN_vkGetPhysicalDeviceMemoryProperties,
                                             "vkGetPhysicalDeviceMemoryProperties");
    auto enumerateExtensions = LOAD_INSTANCE(PFN_vkEnumerateDeviceExtensionProperties,
                                             "vkEnumerateDeviceExtensionProperties");
    auto getFeatures2 =
            LOAD_INSTANCE(PFN_vkGetPhysicalDeviceFeatures2, "vkGetPhysicalDeviceFeatures2");
    auto createDevice = LOAD_INSTANCE(PFN_vkCreateDevice, "vkCreateDevice");
    auto getDeviceProcAddr = LOAD_INSTANCE(PFN_vkGetDeviceProcAddr, "vkGetDeviceProcAddr");
    mGetVideoCapabilities = LOAD_INSTANCE(PFN_vkGetPhysicalDeviceVideoCapabilitiesKHR,
                                          "vkGetPhysicalDeviceVideoCapabilitiesKHR");
    mGetVideoFormatProperties = LOAD_INSTANCE(PFN_vkGetPhysicalDeviceVideoFormatPropertiesKHR,
                                              "vkGetPhysicalDeviceVideoFormatPropertiesKHR");
    mGetImageFormatProperties2 = LOAD_INSTANCE(PFN_vkGetPhysicalDeviceImageFormatProperties2,
                                               "vkGetPhysicalDeviceImageFormatProperties2");
#undef LOAD_INSTANCE
    if (!enumerateDevices || !getQueueFamilies2 || !enumerateExtensions || !createDevice ||
        !getDeviceProcAddr || !mGetVideoCapabilities || !mGetVideoFormatProperties ||
        !mGetImageFormatProperties2 || !getFeatures2) {
        ALOGI("The Vulkan driver has no video entry points");
        return false;
    }

    uint32_t count = 0;
    enumerateDevices(mInstance, &count, nullptr);
    std::vector<VkPhysicalDevice> devices(count);
    enumerateDevices(mInstance, &count, devices.data());
    if (devices.empty()) {
        ALOGI("No Vulkan device");
    }

    static const char* const kRequired[] = {
        VK_KHR_VIDEO_QUEUE_EXTENSION_NAME,
        VK_KHR_VIDEO_DECODE_QUEUE_EXTENSION_NAME,
        VK_KHR_EXTERNAL_MEMORY_FD_EXTENSION_NAME,
        VK_EXT_EXTERNAL_MEMORY_DMA_BUF_EXTENSION_NAME,
        VK_EXT_IMAGE_DRM_FORMAT_MODIFIER_EXTENSION_NAME,
    };

    for (VkPhysicalDevice physical : devices) {
        VkPhysicalDeviceProperties props{};
        getProperties(physical, &props);
        if (props.apiVersion < VK_API_VERSION_1_3) {
            ALOGI("%s reports Vulkan %u.%u: video decoding needs 1.3", props.deviceName,
                  VK_API_VERSION_MAJOR(props.apiVersion), VK_API_VERSION_MINOR(props.apiVersion));
            continue;
        }
        uint32_t extCount = 0;
        enumerateExtensions(physical, nullptr, &extCount, nullptr);
        std::vector<VkExtensionProperties> exts(extCount);
        enumerateExtensions(physical, nullptr, &extCount, exts.data());
        std::set<std::string> available;
        for (const auto& ext : exts) {
            available.insert(ext.extensionName);
        }
        bool hasRequired = true;
        for (const char* name : kRequired) {
            if (!available.count(name)) {
                hasRequired = false;
                break;
            }
        }
        if (!hasRequired) {
            ALOGI("%s has no Vulkan video decoding into DMA-BUFs", props.deviceName);
            continue;
        }

        uint32_t familyCount = 0;
        getQueueFamilies2(physical, &familyCount, nullptr);
        std::vector<VkQueueFamilyProperties2> families(familyCount);
        std::vector<VkQueueFamilyVideoPropertiesKHR> videoProps(familyCount);
        for (uint32_t i = 0; i < familyCount; ++i) {
            videoProps[i].sType = VK_STRUCTURE_TYPE_QUEUE_FAMILY_VIDEO_PROPERTIES_KHR;
            families[i].sType = VK_STRUCTURE_TYPE_QUEUE_FAMILY_PROPERTIES_2;
            families[i].pNext = &videoProps[i];
        }
        getQueueFamilies2(physical, &familyCount, families.data());
        uint32_t family = UINT32_MAX;
        for (uint32_t i = 0; i < familyCount; ++i) {
            if ((families[i].queueFamilyProperties.queueFlags & VK_QUEUE_VIDEO_DECODE_BIT_KHR) &&
                videoProps[i].videoCodecOperations != 0) {
                family = i;
                break;
            }
        }
        if (family == UINT32_MAX) {
            ALOGI("%s has no video decode queue", props.deviceName);
            continue;
        }

        std::vector<const char*> enable(std::begin(kRequired), std::end(kRequired));
        const bool foreign = available.count(VK_EXT_QUEUE_FAMILY_FOREIGN_EXTENSION_NAME) != 0;
        if (foreign) {
            enable.push_back(VK_EXT_QUEUE_FAMILY_FOREIGN_EXTENSION_NAME);
        }
        for (DecoderCodec codec : { DecoderCodec::AVC, DecoderCodec::HEVC, DecoderCodec::VP9,
                                    DecoderCodec::AV1 }) {
            if (available.count(codecExtension(codec)) &&
                (videoProps[family].videoCodecOperations & codecOperation(codec))) {
                enable.push_back(codecExtension(codec));
            }
        }
        const bool vp9 = available.count(VK_KHR_VIDEO_DECODE_VP9_EXTENSION_NAME) != 0;

        VkPhysicalDeviceVideoDecodeVP9FeaturesKHR vp9Features{};
        vp9Features.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VIDEO_DECODE_VP9_FEATURES_KHR;
        VkPhysicalDeviceVulkan13Features features13{};
        features13.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_3_FEATURES;
        features13.pNext = vp9 ? &vp9Features : nullptr;
        VkPhysicalDeviceFeatures2 features{};
        features.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2;
        features.pNext = &features13;
        getFeatures2(physical, &features);
        if (!features13.synchronization2) {
            ALOGI("%s has no synchronization2", props.deviceName);
            continue;
        }
        // Only what the decoder uses.
        VkPhysicalDeviceVideoDecodeVP9FeaturesKHR vp9Enable{};
        vp9Enable.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VIDEO_DECODE_VP9_FEATURES_KHR;
        vp9Enable.videoDecodeVP9 = vp9Features.videoDecodeVP9;
        VkPhysicalDeviceVulkan13Features enable13{};
        enable13.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_3_FEATURES;
        enable13.pNext = vp9 ? &vp9Enable : nullptr;
        enable13.synchronization2 = VK_TRUE;
        VkPhysicalDeviceFeatures2 enableFeatures{};
        enableFeatures.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2;
        enableFeatures.pNext = &enable13;

        const float priority = 1.0f;
        VkDeviceQueueCreateInfo queueInfo{};
        queueInfo.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO;
        queueInfo.queueFamilyIndex = family;
        queueInfo.queueCount = 1;
        queueInfo.pQueuePriorities = &priority;
        VkDeviceCreateInfo deviceInfo{};
        deviceInfo.sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO;
        deviceInfo.pNext = &enableFeatures;
        deviceInfo.queueCreateInfoCount = 1;
        deviceInfo.pQueueCreateInfos = &queueInfo;
        deviceInfo.enabledExtensionCount = static_cast<uint32_t>(enable.size());
        deviceInfo.ppEnabledExtensionNames = enable.data();
        res = createDevice(physical, &deviceInfo, nullptr, &mDevice);
        if (res != VK_SUCCESS) {
            ALOGW("%s: vkCreateDevice for video failed (%d)", props.deviceName, res);
            mDevice = VK_NULL_HANDLE;
            continue;
        }

        bool loaded = true;
#define DROIDLOOM_VK_LOAD(name)                                                              \
    mFns.name = reinterpret_cast<PFN_vk##name>(getDeviceProcAddr(mDevice, "vk" #name));      \
    loaded = loaded && mFns.name != nullptr;
        DROIDLOOM_VK_DEVICE_FUNCTIONS(DROIDLOOM_VK_LOAD)
#undef DROIDLOOM_VK_LOAD
        if (!loaded) {
            ALOGW("%s: video device functions missing", props.deviceName);
            if (mFns.DestroyDevice) {
                mFns.DestroyDevice(mDevice, nullptr);
            }
            mDevice = VK_NULL_HANDLE;
            continue;
        }

        mPhysicalDevice = physical;
        mQueueFamily = family;
        mQueueOperations = videoProps[family].videoCodecOperations;
        mForeignQueueFamily = foreign ? VK_QUEUE_FAMILY_FOREIGN_EXT : VK_QUEUE_FAMILY_EXTERNAL;
        mFns.GetDeviceQueue(mDevice, family, 0, &mQueue);
        getMemoryProperties(physical, &mMemoryProperties);

        bool any = false;
        for (DecoderCodec codec : { DecoderCodec::AVC, DecoderCodec::HEVC, DecoderCodec::VP9,
                                    DecoderCodec::AV1 }) {
            if (!available.count(codecExtension(codec))) {
                continue;
            }
            if (codec == DecoderCodec::VP9 && !vp9Features.videoDecodeVP9) {
                continue;
            }
            any = probeCodec(codec) || any;
        }
        if (!any) {
            ALOGI("%s decodes no supported codec into DMA-BUFs", props.deviceName);
            mFns.DestroyDevice(mDevice, nullptr);
            mDevice = VK_NULL_HANDLE;
            continue;
        }
        ALOGI("Vulkan video decoding on %s, queue family %u", props.deviceName, family);
        return true;
    }
    return false;
}

bool VulkanContext::profileCapabilities(const VkVideoProfileInfoKHR& profile,
                                        ProfileCapabilities* out) const {
    if (!(mQueueOperations & profile.videoCodecOperation)) {
        return false;
    }
    VkVideoDecodeH264CapabilitiesKHR h264{};
    h264.sType = VK_STRUCTURE_TYPE_VIDEO_DECODE_H264_CAPABILITIES_KHR;
    VkVideoDecodeH265CapabilitiesKHR h265{};
    h265.sType = VK_STRUCTURE_TYPE_VIDEO_DECODE_H265_CAPABILITIES_KHR;
    VkVideoDecodeVP9CapabilitiesKHR vp9{};
    vp9.sType = VK_STRUCTURE_TYPE_VIDEO_DECODE_VP9_CAPABILITIES_KHR;
    VkVideoDecodeAV1CapabilitiesKHR av1{};
    av1.sType = VK_STRUCTURE_TYPE_VIDEO_DECODE_AV1_CAPABILITIES_KHR;

    *out = ProfileCapabilities();
    out->decodeCaps.sType = VK_STRUCTURE_TYPE_VIDEO_DECODE_CAPABILITIES_KHR;
    switch (profile.videoCodecOperation) {
        case VK_VIDEO_CODEC_OPERATION_DECODE_H264_BIT_KHR: out->decodeCaps.pNext = &h264; break;
        case VK_VIDEO_CODEC_OPERATION_DECODE_H265_BIT_KHR: out->decodeCaps.pNext = &h265; break;
        case VK_VIDEO_CODEC_OPERATION_DECODE_VP9_BIT_KHR: out->decodeCaps.pNext = &vp9; break;
        case VK_VIDEO_CODEC_OPERATION_DECODE_AV1_BIT_KHR: out->decodeCaps.pNext = &av1; break;
        default: return false;
    }
    out->caps.sType = VK_STRUCTURE_TYPE_VIDEO_CAPABILITIES_KHR;
    out->caps.pNext = &out->decodeCaps;
    if (mGetVideoCapabilities(mPhysicalDevice, &profile, &out->caps) != VK_SUCCESS) {
        return false;
    }
    out->caps.pNext = nullptr;
    out->decodeCaps.pNext = nullptr;
    if (!(out->decodeCaps.flags & VK_VIDEO_DECODE_CAPABILITY_DPB_AND_OUTPUT_DISTINCT_BIT_KHR)) {
        // Decoding into the app's buffers needs separate reference pictures.
        return false;
    }

    VkVideoProfileListInfoKHR list{};
    list.sType = VK_STRUCTURE_TYPE_VIDEO_PROFILE_LIST_INFO_KHR;
    list.profileCount = 1;
    list.pProfiles = &profile;
    auto formats = [&](VkImageUsageFlags usage) {
        VkPhysicalDeviceVideoFormatInfoKHR info{};
        info.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VIDEO_FORMAT_INFO_KHR;
        info.pNext = &list;
        info.imageUsage = usage;
        uint32_t n = 0;
        std::vector<VkVideoFormatPropertiesKHR> props;
        if (mGetVideoFormatProperties(mPhysicalDevice, &info, &n, nullptr) != VK_SUCCESS) {
            return props;
        }
        props.resize(n);
        for (auto& p : props) {
            p.sType = VK_STRUCTURE_TYPE_VIDEO_FORMAT_PROPERTIES_KHR;
        }
        if (mGetVideoFormatProperties(mPhysicalDevice, &info, &n, props.data()) != VK_SUCCESS) {
            props.clear();
        }
        props.resize(n);
        return props;
    };

    const uint32_t bitDepth =
            profile.lumaBitDepth == VK_VIDEO_COMPONENT_BIT_DEPTH_10_BIT_KHR ? 10 : 8;
    const VkFormat wanted = outputFormatFor(bitDepth);
    for (const auto& p : formats(VK_IMAGE_USAGE_VIDEO_DECODE_DST_BIT_KHR)) {
        if (p.format == wanted && p.imageTiling == VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT) {
            out->outputFormat = wanted;
        }
    }
    if (out->outputFormat == VK_FORMAT_UNDEFINED) {
        return false;
    }
    for (const auto& p : formats(VK_IMAGE_USAGE_VIDEO_DECODE_DPB_BIT_KHR)) {
        if (p.imageTiling == VK_IMAGE_TILING_OPTIMAL) {
            out->dpbFormat = p.format;
            out->dpbCreateFlags = p.imageCreateFlags;
            break;
        }
    }
    if (out->dpbFormat == VK_FORMAT_UNDEFINED) {
        return false;
    }

    // Gralloc buffers are linear: the output format must take the linear
    // modifier with video usage.
    VkPhysicalDeviceImageDrmFormatModifierInfoEXT modifier{};
    modifier.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_IMAGE_DRM_FORMAT_MODIFIER_INFO_EXT;
    modifier.pNext = &list;
    modifier.drmFormatModifier = kDrmFormatModLinear;
    modifier.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
    VkPhysicalDeviceExternalImageFormatInfo external{};
    external.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_IMAGE_FORMAT_INFO;
    external.pNext = &modifier;
    external.handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
    VkPhysicalDeviceImageFormatInfo2 imageInfo{};
    imageInfo.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_IMAGE_FORMAT_INFO_2;
    imageInfo.pNext = &external;
    imageInfo.format = out->outputFormat;
    imageInfo.type = VK_IMAGE_TYPE_2D;
    imageInfo.tiling = VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT;
    imageInfo.usage = VK_IMAGE_USAGE_VIDEO_DECODE_DST_BIT_KHR;
    VkExternalImageFormatProperties externalProps{};
    externalProps.sType = VK_STRUCTURE_TYPE_EXTERNAL_IMAGE_FORMAT_PROPERTIES;
    VkImageFormatProperties2 imageProps{};
    imageProps.sType = VK_STRUCTURE_TYPE_IMAGE_FORMAT_PROPERTIES_2;
    imageProps.pNext = &externalProps;
    if (mGetImageFormatProperties2(mPhysicalDevice, &imageInfo, &imageProps) != VK_SUCCESS) {
        return false;
    }
    if (!(externalProps.externalMemoryProperties.externalMemoryFeatures &
          VK_EXTERNAL_MEMORY_FEATURE_IMPORTABLE_BIT)) {
        return false;
    }
    return true;
}

bool VulkanContext::probeCodec(DecoderCodec codec) {
    VkVideoDecodeH264ProfileInfoKHR h264{};
    h264.sType = VK_STRUCTURE_TYPE_VIDEO_DECODE_H264_PROFILE_INFO_KHR;
    h264.stdProfileIdc = STD_VIDEO_H264_PROFILE_IDC_HIGH;
    h264.pictureLayout = VK_VIDEO_DECODE_H264_PICTURE_LAYOUT_PROGRESSIVE_KHR;
    VkVideoDecodeH265ProfileInfoKHR h265{};
    h265.sType = VK_STRUCTURE_TYPE_VIDEO_DECODE_H265_PROFILE_INFO_KHR;
    h265.stdProfileIdc = STD_VIDEO_H265_PROFILE_IDC_MAIN;
    VkVideoDecodeVP9ProfileInfoKHR vp9{};
    vp9.sType = VK_STRUCTURE_TYPE_VIDEO_DECODE_VP9_PROFILE_INFO_KHR;
    vp9.stdProfile = STD_VIDEO_VP9_PROFILE_0;
    VkVideoDecodeAV1ProfileInfoKHR av1{};
    av1.sType = VK_STRUCTURE_TYPE_VIDEO_DECODE_AV1_PROFILE_INFO_KHR;
    av1.stdProfile = STD_VIDEO_AV1_PROFILE_MAIN;
    av1.filmGrainSupport = VK_TRUE;

    const void* codecProfile = nullptr;
    switch (codec) {
        case DecoderCodec::AVC: codecProfile = &h264; break;
        case DecoderCodec::HEVC: codecProfile = &h265; break;
        case DecoderCodec::VP9: codecProfile = &vp9; break;
        case DecoderCodec::AV1: codecProfile = &av1; break;
    }
    VkVideoProfileInfoKHR profile = videoProfile(codecOperation(codec), 8, codecProfile);
    ProfileCapabilities caps;
    if (!profileCapabilities(profile, &caps) && codec == DecoderCodec::AV1) {
        // Film grain needs distinct output pictures some drivers lack.
        av1.filmGrainSupport = VK_FALSE;
        if (!profileCapabilities(profile, &caps)) {
            caps.outputFormat = VK_FORMAT_UNDEFINED;
        }
    }
    if (caps.outputFormat == VK_FORMAT_UNDEFINED) {
        ALOGI("%s: no decoding into linear DMA-BUFs with separate references", codecName(codec));
        return false;
    }
    CodecSupport& support = mSupport[static_cast<size_t>(codec)];
    support.supported = true;
    support.maxCodedExtent = caps.caps.maxCodedExtent;
    support.maxDpbSlots = caps.caps.maxDpbSlots;
    support.maxActiveReferences = caps.caps.maxActiveReferencePictures;
    ALOGI("%s: up to %ux%u, %u reference slots", codecName(codec), support.maxCodedExtent.width,
          support.maxCodedExtent.height, support.maxDpbSlots);
    return true;
}

uint32_t VulkanContext::memoryType(uint32_t typeBits, VkMemoryPropertyFlags properties) const {
    for (uint32_t i = 0; i < mMemoryProperties.memoryTypeCount; ++i) {
        if ((typeBits & (1u << i)) &&
            (mMemoryProperties.memoryTypes[i].propertyFlags & properties) == properties) {
            return i;
        }
    }
    return UINT32_MAX;
}

VkResult VulkanContext::submit(const VkSubmitInfo2& info, VkFence fence) {
    std::lock_guard<std::mutex> lock(mQueueMutex);
    return mFns.QueueSubmit2(mQueue, 1, &info, fence);
}

}  // namespace droidloom::vkc2
