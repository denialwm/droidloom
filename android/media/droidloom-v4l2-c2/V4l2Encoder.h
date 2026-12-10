/*
 * Copyright 2026 Denial OS / Droidloom Contributors
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 */

#pragma once

#include <cstdint>
#include <deque>
#include <memory>
#include <vector>

#include "V4l2Component.h"
#include "V4l2Device.h"

namespace droidloom::v4l2c2 {

enum class EncoderCodec {
    AVC,
    HEVC,
};

const char* encoderComponentName(EncoderCodec codec);
const char* encoderMediaType(EncoderCodec codec);
uint32_t encoderV4l2Fourcc(EncoderCodec codec);

class V4l2EncoderIntf : public V4l2InterfaceBase {
public:
    V4l2EncoderIntf(const std::shared_ptr<C2ReflectorHelper>& reflector, EncoderCodec codec);
    ~V4l2EncoderIntf() override = default;

    EncoderCodec codec() const { return mCodec; }
    uint32_t width() const { return mSize->width; }
    uint32_t height() const { return mSize->height; }
    float frameRate() const { return mFrameRate->value; }
    uint32_t bitrate() const { return mBitrate->value; }
    C2Config::bitrate_mode_t bitrateMode() const { return mBitrateMode->value; }
    int64_t syncFramePeriodUs() const { return mSyncFramePeriod->value; }
    C2Config::profile_t profile() const { return mProfileLevel->profile; }
    C2Color::matrix_t colorMatrix() const { return mColorAspects->matrix; }
    C2Color::range_t colorRange() const { return mColorAspects->range; }

    bool consumeRequestSyncFrame();

private:
    EncoderCodec mCodec;
    std::shared_ptr<C2StreamUsageTuning::input> mUsage;
    std::shared_ptr<C2ComponentAttributesSetting> mAttrib;
    std::shared_ptr<C2StreamPictureSizeInfo::input> mSize;
    std::shared_ptr<C2StreamGopTuning::output> mGop;
    std::shared_ptr<C2StreamFrameRateInfo::output> mFrameRate;
    std::shared_ptr<C2StreamBitrateModeTuning::output> mBitrateMode;
    std::shared_ptr<C2StreamBitrateInfo::output> mBitrate;
    std::shared_ptr<C2StreamIntraRefreshTuning::output> mIntraRefresh;
    std::shared_ptr<C2StreamProfileLevelInfo::output> mProfileLevel;
    std::shared_ptr<C2StreamRequestSyncFrameTuning::output> mRequestSync;
    std::shared_ptr<C2StreamSyncFrameIntervalTuning::output> mSyncFramePeriod;
    std::shared_ptr<C2StreamColorAspectsInfo::input> mColorAspects;
    std::shared_ptr<C2StreamColorAspectsInfo::output> mCodedColorAspects;
    std::shared_ptr<C2StreamPixelFormatInfo::input> mPixelFormat;
};

class V4l2Encoder : public V4l2Component {
public:
    V4l2Encoder(const std::shared_ptr<V4l2EncoderIntf>& intf, c2_node_id_t id);
    ~V4l2Encoder() override;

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
    struct PendingFrame {
        uint64_t frameIndex = 0;
        uint64_t ptsUs = 0;
    };

    bool initV4l2();
    void closeV4l2();
    void reclaimOutputBuffers();
    int findFreeOutputBuffer();
    bool drainCaptureOnce(const std::shared_ptr<C2BlockPool>& pool,
                          const std::unique_ptr<C2Work>* currentWork,
                          bool* outGotLast);
    void deliverEncodedPacket(const DequeuedBuffer& dq,
                              const std::shared_ptr<C2BlockPool>& pool,
                              const std::unique_ptr<C2Work>* currentWork);
    void drainHardware(const std::shared_ptr<C2BlockPool>& pool,
                       const std::unique_ptr<C2Work>* currentWork);
    void finishRemainingAsDropped();

    std::shared_ptr<V4l2EncoderIntf> mEncIntf;
    V4l2Device mDev;
    bool mInitialized = false;
    bool mOutputStreaming = false;
    bool mCaptureStreaming = false;
    bool mErrorSignalled = false;
    bool mCsdEmitted = false;

    uint32_t mWidth = 0;
    uint32_t mHeight = 0;
    uint32_t mAppliedBitrate = 0;

    PlaneLayout mOutputLayout = {};
    PlaneLayout mCaptureLayout = {};
    std::vector<MmapBuffer> mOutputBufs;
    std::vector<MmapBuffer> mCaptureBufs;
    std::deque<PendingFrame> mPendingFrames;
};

}  // namespace droidloom::v4l2c2
