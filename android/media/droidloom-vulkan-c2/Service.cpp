/*
 * Copyright 2026 Denial OS / Droidloom Contributors
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 */

#define LOG_TAG "android.hardware.media.c2-service.droidloom-vulkan"

#include <memory>

#include <log/log.h>

#include "Store.h"
#include "VulkanContext.h"
#include "VulkanDecoder.h"

namespace droidloom::vkc2 {

namespace {

// Registers a decoder for each codec the GPU decodes into gralloc buffers.
// A codec it does not decode stays with Android's software decoder.
void registerDecoders(c2::Store& store) {
    std::shared_ptr<VulkanContext> context = VulkanContext::create();
    if (!context) {
        ALOGI("No Vulkan video decoding; apps keep the software decoders");
        return;
    }
    for (DecoderCodec codec : { DecoderCodec::AVC, DecoderCodec::HEVC, DecoderCodec::VP9,
                                DecoderCodec::AV1 }) {
        if (!context->support(codec).supported || !hasParser(codec)) {
            continue;
        }
        store.addComponent<DecoderIntf>(
                C2Component::KIND_DECODER, c2::decoderComponentName(codec),
                c2::decoderMediaType(codec), codec,
                [context](const std::shared_ptr<DecoderIntf>& intf, c2_node_id_t id) {
                    return std::make_shared<VulkanDecoder>(intf, id, context);
                });
    }
}

}  // namespace

}  // namespace droidloom::vkc2

int main(int /*argc*/, char** /*argv*/) {
    auto store = std::make_shared<droidloom::c2::Store>();
    droidloom::vkc2::registerDecoders(*store);
    return droidloom::c2::runStoreService(store);
}
