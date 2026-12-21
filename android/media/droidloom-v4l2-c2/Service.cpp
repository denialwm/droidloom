/*
 * Copyright 2026 Denial OS / Droidloom Contributors
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 */

#define LOG_TAG "android.hardware.media.c2-service.droidloom"

#include <algorithm>
#include <memory>
#include <vector>

#include <log/log.h>

#include "Store.h"
#include "V4l2Decoder.h"
#include "V4l2Device.h"
#include "V4l2Encoder.h"

namespace droidloom::v4l2c2 {

namespace {

void addDecoder(c2::Store& store, DecoderCodec codec) {
    store.addComponent<DecoderIntf>(
            C2Component::KIND_DECODER, decoderComponentName(codec), decoderMediaType(codec), codec,
            [](const std::shared_ptr<DecoderIntf>& intf, c2_node_id_t id) {
                return std::make_shared<V4l2Decoder>(intf, id);
            });
}

void addEncoder(c2::Store& store, EncoderCodec codec) {
    store.addComponent<V4l2EncoderIntf>(
            C2Component::KIND_ENCODER, encoderComponentName(codec), encoderMediaType(codec), codec,
            [](const std::shared_ptr<V4l2EncoderIntf>& intf, c2_node_id_t id) {
                return std::make_shared<V4l2Encoder>(intf, id);
            });
}

void registerSupportedCodecs(c2::Store& store) {
    auto decFmts = probeDeviceFormats(kDecoderDevicePath, V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE);
    auto hasDec = [&](uint32_t fourcc) {
        return std::find(decFmts.begin(), decFmts.end(), fourcc) != decFmts.end();
    };
    if (hasDec(V4L2_PIX_FMT_H264)) addDecoder(store, DecoderCodec::AVC);
    if (hasDec(V4L2_PIX_FMT_HEVC)) addDecoder(store, DecoderCodec::HEVC);
    if (hasDec(V4L2_PIX_FMT_VP9)) addDecoder(store, DecoderCodec::VP9);
    if (hasDec(V4L2_PIX_FMT_AV1)) addDecoder(store, DecoderCodec::AV1);

    auto encFmts = probeDeviceFormats(kEncoderDevicePath, V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE);
    auto hasEnc = [&](uint32_t fourcc) {
        return std::find(encFmts.begin(), encFmts.end(), fourcc) != encFmts.end();
    };
    if (hasEnc(V4L2_PIX_FMT_H264)) addEncoder(store, EncoderCodec::AVC);
    if (hasEnc(V4L2_PIX_FMT_HEVC)) addEncoder(store, EncoderCodec::HEVC);

    if (store.empty()) {
        ALOGI("No host V4L2 M2M video codecs detected; falling back to software codecs");
    }
}

}  // namespace

}  // namespace droidloom::v4l2c2

int main(int /*argc*/, char** /*argv*/) {
    auto store = std::make_shared<droidloom::c2::Store>();
    droidloom::v4l2c2::registerSupportedCodecs(*store);
    return droidloom::c2::runStoreService(store);
}
