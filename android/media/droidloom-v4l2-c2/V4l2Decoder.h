/*
 * Copyright 2026 Denial OS / Droidloom Contributors
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 */

#pragma once

#include <cstdint>
#include <memory>
#include <set>
#include <vector>

#include "V4l2Component.h"
#include "V4l2Device.h"

namespace droidloom::v4l2c2 {

enum class DecoderCodec {
    AVC,
    HEVC,
    VP9,
    AV1,
};

const char* decoderComponentName(DecoderCodec codec);
const char* decoderMediaType(DecoderCodec codec);
uint32_t decoderV4l2Fourcc(DecoderCodec codec);

class V4l2DecoderIntf : public V4l2InterfaceBase {
public:
    V4l2DecoderIntf(const std::shared_ptr<C2ReflectorHelper>& reflector, DecoderCodec codec);
    ~V4l2DecoderIntf() override = default;

    DecoderCodec codec() const { return mCodec; }
    uint32_t width() const { return mSize->width; }
    uint32_t height() const { return mSize->height; }
    std::shared_ptr<C2StreamColorAspectsInfo::output> colorAspects() const { return mColorAspects; }

    void setPictureSize(uint32_t w, uint32_t h);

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

class V4l2Decoder : public V4l2Component {
public:
    V4l2Decoder(const std::shared_ptr<V4l2DecoderIntf>& intf, c2_node_id_t id);
    ~V4l2Decoder() override;

protected:
    c2_status_t onInit() override;
    c2_status_t onStop() override;
    void onReset() override;
    void onRelease() override;
    c2_status_t onFlush() override;
    void process(const std::unique_ptr<C2Work>& work,
                 const std::shared_ptr<C2BlockPool>& pool) override;
    c2_status_t drain(drain_mode_t mode,
                      const std::shared_ptr<C2BlockPool>& pool) override;
    int hardwarePollFd() const override { return mInitialized ? mDev.fd() : -1; }
    void onPollReady(const std::shared_ptr<C2BlockPool>& pool) override;

private:
    bool initV4l2();
    void closeV4l2();
    bool setupCaptureQueue();
    void reclaimOutputBuffers();
    int findFreeOutputBuffer();
    bool drainCaptureOnce(const std::shared_ptr<C2BlockPool>& pool,
                          const std::unique_ptr<C2Work>* currentWork,
                          bool* outGotLast);
    bool handleEvents(const std::shared_ptr<C2BlockPool>& pool,
                      const std::unique_ptr<C2Work>* currentWork);
    void deliverDecodedFrame(const DequeuedBuffer& dq,
                             const std::shared_ptr<C2BlockPool>& pool,
                             const std::unique_ptr<C2Work>* currentWork);
    void drainHardware(const std::shared_ptr<C2BlockPool>& pool,
                       const std::unique_ptr<C2Work>* currentWork);
    void finishRemainingAsDropped();

    std::shared_ptr<V4l2DecoderIntf> mDecIntf;
    V4l2Device mDev;
    bool mInitialized = false;
    bool mOutputStreaming = false;
    bool mCaptureStreaming = false;
    bool mCaptureConfigured = false;
    bool mErrorSignalled = false;

    PlaneLayout mOutputLayout = {};
    PlaneLayout mCaptureLayout = {};
    std::vector<MmapBuffer> mOutputBufs;
    std::vector<MmapBuffer> mCaptureBufs;

    std::vector<uint8_t> mCsdPending;
    std::vector<uint8_t> mCsdSaved;
    bool mNeedCsdPrepend = false;

    uint32_t mReportedWidth = 0;
    uint32_t mReportedHeight = 0;
    uint32_t mMinCaptureBufs = 6;
    std::set<uint64_t> mInFlightIndices;
};

}  // namespace droidloom::v4l2c2
