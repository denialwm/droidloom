/*
 * Copyright 2026 Denial OS / Droidloom Contributors
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 */

#pragma once

#include <cstdint>
#include <memory>

#include "Component.h"

namespace droidloom::c2 {

enum class DecoderCodec {
    AVC,
    HEVC,
    VP9,
    AV1,
};

const char* decoderComponentName(DecoderCodec codec);
const char* decoderMediaType(DecoderCodec codec);

// The Codec2 parameters of a video decoder, whatever decodes behind it.
class DecoderIntf : public InterfaceBase {
public:
    DecoderIntf(const std::shared_ptr<C2ReflectorHelper>& reflector, DecoderCodec codec);
    ~DecoderIntf() override = default;

    DecoderCodec codec() const { return mCodec; }
    uint32_t width() const { return mSize->width; }
    uint32_t height() const { return mSize->height; }
    uint32_t outputDelay() const { return mActualOutputDelay->value; }
    std::shared_ptr<C2StreamColorAspectsInfo::output> colorAspects() const { return mColorAspects; }

    void setPictureSize(uint32_t w, uint32_t h);
    void setOutputDelay(uint32_t frames);
    void setCodedColorAspects(const C2StreamColorAspectsInfo::input& aspects);

private:
    DecoderCodec mCodec;
    std::shared_ptr<C2ComponentAttributesSetting> mAttrib;
    std::shared_ptr<C2PortActualDelayTuning::output> mActualOutputDelay;
    std::shared_ptr<C2StreamPictureSizeInfo::output> mSize;
    std::shared_ptr<C2StreamMaxPictureSizeTuning::output> mMaxSize;
    std::shared_ptr<C2StreamProfileLevelInfo::input> mProfileLevel;
    std::shared_ptr<C2StreamMaxBufferSizeInfo::input> mMaxInputSize;
    std::shared_ptr<C2StreamColorInfo::output> mColorInfo;
    std::shared_ptr<C2StreamColorAspectsTuning::output> mDefaultColorAspects;
    std::shared_ptr<C2StreamColorAspectsInfo::input> mCodedColorAspects;
    std::shared_ptr<C2StreamColorAspectsInfo::output> mColorAspects;
    std::shared_ptr<C2StreamPixelFormatInfo::output> mPixelFormat;
};

}  // namespace droidloom::c2
