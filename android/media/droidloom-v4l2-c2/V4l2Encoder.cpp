/*
 * Copyright 2026 Denial OS / Droidloom Contributors
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 */

#define LOG_TAG "DroidloomV4l2Enc"

#include "V4l2Encoder.h"

#include <poll.h>
#include <system/graphics.h>

#include <algorithm>
#include <chrono>
#include <cinttypes>
#include <cmath>
#include <cstring>
#include <thread>

#include <log/log.h>
#include <media/stagefright/foundation/MediaDefs.h>

namespace droidloom::v4l2c2 {

namespace {

constexpr uint32_t kEncoderOutputBufCount = 6;
constexpr uint32_t kEncoderCaptureBufCount = 8;
constexpr uint32_t kMinBitrate = 64000;
constexpr uint32_t kMaxBitrate = 120000000;

C2R EncSizeSetter(bool /*mayBlock*/,
                  const C2InterfaceHelper::C2P<C2StreamPictureSizeInfo::input>& oldMe,
                  C2InterfaceHelper::C2P<C2StreamPictureSizeInfo::input>& me) {
    C2R res = C2R::Ok();
    if (!me.F(me.v.width).supportsAtAll(me.v.width)) {
        res = res.plus(C2SettingResultBuilder::BadValue(me.F(me.v.width)));
        me.set().width = oldMe.v.width;
    }
    if (!me.F(me.v.height).supportsAtAll(me.v.height)) {
        res = res.plus(C2SettingResultBuilder::BadValue(me.F(me.v.height)));
        me.set().height = oldMe.v.height;
    }
    return res;
}

C2R EncBitrateSetter(bool /*mayBlock*/,
                     C2InterfaceHelper::C2P<C2StreamBitrateInfo::output>& me) {
    if (me.v.value < kMinBitrate) {
        me.set().value = kMinBitrate;
    } else if (me.v.value > kMaxBitrate) {
        me.set().value = kMaxBitrate;
    }
    return C2R::Ok();
}

C2R EncGopSetter(bool /*mayBlock*/, C2InterfaceHelper::C2P<C2StreamGopTuning::output>& /*me*/) {
    return C2R::Ok();
}

C2R EncIntraRefreshSetter(bool /*mayBlock*/,
                          C2InterfaceHelper::C2P<C2StreamIntraRefreshTuning::output>& me) {
    if (me.v.period < 1.0f) {
        me.set().mode = C2Config::INTRA_REFRESH_DISABLED;
        me.set().period = 0.0f;
    }
    return C2R::Ok();
}

C2R EncProfileLevelSetter(
        bool /*mayBlock*/,
        C2InterfaceHelper::C2P<C2StreamProfileLevelInfo::output>& /*me*/,
        const C2InterfaceHelper::C2P<C2StreamPictureSizeInfo::input>& /*size*/,
        const C2InterfaceHelper::C2P<C2StreamFrameRateInfo::output>& /*frameRate*/,
        const C2InterfaceHelper::C2P<C2StreamBitrateInfo::output>& /*bitrate*/) {
    return C2R::Ok();
}

C2R EncColorAspectsSetter(bool /*mayBlock*/,
                          C2InterfaceHelper::C2P<C2StreamColorAspectsInfo::input>& me) {
    if (me.v.range > C2Color::RANGE_OTHER) {
        me.set().range = C2Color::RANGE_OTHER;
    }
    if (me.v.primaries > C2Color::PRIMARIES_OTHER) {
        me.set().primaries = C2Color::PRIMARIES_OTHER;
    }
    if (me.v.transfer > C2Color::TRANSFER_OTHER) {
        me.set().transfer = C2Color::TRANSFER_OTHER;
    }
    if (me.v.matrix > C2Color::MATRIX_OTHER) {
        me.set().matrix = C2Color::MATRIX_OTHER;
    }
    return C2R::Ok();
}

C2R EncCodedColorAspectsSetter(
        bool /*mayBlock*/,
        C2InterfaceHelper::C2P<C2StreamColorAspectsInfo::output>& me,
        const C2InterfaceHelper::C2P<C2StreamColorAspectsInfo::input>& coded) {
    me.set().range = coded.v.range;
    me.set().primaries = coded.v.primaries;
    me.set().transfer = coded.v.transfer;
    me.set().matrix = coded.v.matrix;
    return C2R::Ok();
}

int32_t mapAvcProfile(C2Config::profile_t profile) {
    switch (profile) {
        case C2Config::PROFILE_AVC_CONSTRAINED_BASELINE:
            return V4L2_MPEG_VIDEO_H264_PROFILE_CONSTRAINED_BASELINE;
        case C2Config::PROFILE_AVC_BASELINE:
            return V4L2_MPEG_VIDEO_H264_PROFILE_BASELINE;
        case C2Config::PROFILE_AVC_MAIN:
            return V4L2_MPEG_VIDEO_H264_PROFILE_MAIN;
        case C2Config::PROFILE_AVC_CONSTRAINED_HIGH:
            return V4L2_MPEG_VIDEO_H264_PROFILE_CONSTRAINED_HIGH;
        case C2Config::PROFILE_AVC_HIGH:
        case C2Config::PROFILE_AVC_PROGRESSIVE_HIGH:
        default:
            return V4L2_MPEG_VIDEO_H264_PROFILE_HIGH;
    }
}

}  // namespace

const char* encoderComponentName(EncoderCodec codec) {
    switch (codec) {
        case EncoderCodec::AVC: return "c2.droidloom.avc.encoder";
        case EncoderCodec::HEVC: return "c2.droidloom.hevc.encoder";
    }
}

const char* encoderMediaType(EncoderCodec codec) {
    switch (codec) {
        case EncoderCodec::AVC: return android::MEDIA_MIMETYPE_VIDEO_AVC;
        case EncoderCodec::HEVC: return android::MEDIA_MIMETYPE_VIDEO_HEVC;
    }
}

uint32_t encoderV4l2Fourcc(EncoderCodec codec) {
    switch (codec) {
        case EncoderCodec::AVC: return V4L2_PIX_FMT_H264;
        case EncoderCodec::HEVC: return V4L2_PIX_FMT_HEVC;
    }
}

V4l2EncoderIntf::V4l2EncoderIntf(const std::shared_ptr<C2ReflectorHelper>& reflector,
                                 EncoderCodec codec)
    : c2::InterfaceBase(reflector,
                       encoderComponentName(codec),
                       C2Component::KIND_ENCODER,
                       encoderMediaType(codec)),
      mCodec(codec) {
    reflector->addStructDescriptors<C2GopLayerStruct>();
    addZeroPrivateBuffers();
    addZeroReferences();
    addZeroInputLatency();
    addZeroOutputLatency();
    addZeroPipelineLatency();
    addNoTimeStretch();

    addParameter(
            DefineParam(mUsage, C2_PARAMKEY_INPUT_STREAM_USAGE)
            .withConstValue(new C2StreamUsageTuning::input(
                    0u, static_cast<uint64_t>(C2MemoryUsage::CPU_READ)))
            .build());

    addParameter(
            DefineParam(mAttrib, C2_PARAMKEY_COMPONENT_ATTRIBUTES)
            .withConstValue(new C2ComponentAttributesSetting(C2Component::ATTRIB_IS_TEMPORAL))
            .build());

    addParameter(
            DefineParam(mSize, C2_PARAMKEY_PICTURE_SIZE)
            .withDefault(new C2StreamPictureSizeInfo::input(0u, 320, 240))
            .withFields({
                C2F(mSize, width).inRange(128, 4096, 2),
                C2F(mSize, height).inRange(128, 4096, 2),
            })
            .withSetter(EncSizeSetter)
            .build());

    addParameter(
            DefineParam(mGop, C2_PARAMKEY_GOP)
            .withDefault(C2StreamGopTuning::output::AllocShared(0u, 0u))
            .withFields({
                C2F(mGop, m.values[0].type_).any(),
                C2F(mGop, m.values[0].count).any(),
            })
            .withSetter(EncGopSetter)
            .build());

    addParameter(
            DefineParam(mFrameRate, C2_PARAMKEY_FRAME_RATE)
            .withDefault(new C2StreamFrameRateInfo::output(0u, 30.0f))
            .withFields({ C2F(mFrameRate, value).greaterThan(0.0f) })
            .withSetter(c2::Setter<decltype(*mFrameRate)>::StrictValueWithNoDeps)
            .build());

    addParameter(
            DefineParam(mBitrateMode, C2_PARAMKEY_BITRATE_MODE)
            .withDefault(new C2StreamBitrateModeTuning::output(0u, C2Config::BITRATE_VARIABLE))
            .withFields({
                C2F(mBitrateMode, value).oneOf({
                    C2Config::BITRATE_CONST,
                    C2Config::BITRATE_VARIABLE,
                    C2Config::BITRATE_IGNORE,
                }),
            })
            .withSetter(c2::Setter<decltype(*mBitrateMode)>::StrictValueWithNoDeps)
            .build());

    addParameter(
            DefineParam(mBitrate, C2_PARAMKEY_BITRATE)
            .withDefault(new C2StreamBitrateInfo::output(0u, 2000000))
            .withFields({ C2F(mBitrate, value).inRange(kMinBitrate, kMaxBitrate) })
            .withSetter(EncBitrateSetter)
            .build());

    addParameter(
            DefineParam(mIntraRefresh, C2_PARAMKEY_INTRA_REFRESH)
            .withDefault(new C2StreamIntraRefreshTuning::output(
                    0u, C2Config::INTRA_REFRESH_DISABLED, 0.0f))
            .withFields({
                C2F(mIntraRefresh, mode).oneOf({
                    C2Config::INTRA_REFRESH_DISABLED,
                    C2Config::INTRA_REFRESH_ARBITRARY,
                }),
                C2F(mIntraRefresh, period).any(),
            })
            .withSetter(EncIntraRefreshSetter)
            .build());

    if (codec == EncoderCodec::AVC) {
        addParameter(
                DefineParam(mProfileLevel, C2_PARAMKEY_PROFILE_LEVEL)
                .withDefault(new C2StreamProfileLevelInfo::output(
                        0u, C2Config::PROFILE_AVC_HIGH, C2Config::LEVEL_AVC_5_1))
                .withFields({
                    C2F(mProfileLevel, profile).oneOf({
                        C2Config::PROFILE_AVC_CONSTRAINED_BASELINE,
                        C2Config::PROFILE_AVC_BASELINE,
                        C2Config::PROFILE_AVC_MAIN,
                        C2Config::PROFILE_AVC_CONSTRAINED_HIGH,
                        C2Config::PROFILE_AVC_PROGRESSIVE_HIGH,
                        C2Config::PROFILE_AVC_HIGH,
                    }),
                    C2F(mProfileLevel, level).oneOf({
                        C2Config::LEVEL_AVC_1, C2Config::LEVEL_AVC_1B,
                        C2Config::LEVEL_AVC_1_1, C2Config::LEVEL_AVC_1_2,
                        C2Config::LEVEL_AVC_1_3, C2Config::LEVEL_AVC_2,
                        C2Config::LEVEL_AVC_2_1, C2Config::LEVEL_AVC_2_2,
                        C2Config::LEVEL_AVC_3, C2Config::LEVEL_AVC_3_1,
                        C2Config::LEVEL_AVC_3_2, C2Config::LEVEL_AVC_4,
                        C2Config::LEVEL_AVC_4_1, C2Config::LEVEL_AVC_4_2,
                        C2Config::LEVEL_AVC_5, C2Config::LEVEL_AVC_5_1,
                        C2Config::LEVEL_AVC_5_2,
                    }),
                })
                .withSetter(EncProfileLevelSetter, mSize, mFrameRate, mBitrate)
                .build());
    } else {
        addParameter(
                DefineParam(mProfileLevel, C2_PARAMKEY_PROFILE_LEVEL)
                .withDefault(new C2StreamProfileLevelInfo::output(
                        0u, C2Config::PROFILE_HEVC_MAIN, C2Config::LEVEL_HEVC_MAIN_5_1))
                .withFields({
                    C2F(mProfileLevel, profile).oneOf({
                        C2Config::PROFILE_HEVC_MAIN,
                        C2Config::PROFILE_HEVC_MAIN_STILL,
                    }),
                    C2F(mProfileLevel, level).oneOf({
                        C2Config::LEVEL_HEVC_MAIN_1, C2Config::LEVEL_HEVC_MAIN_2,
                        C2Config::LEVEL_HEVC_MAIN_2_1, C2Config::LEVEL_HEVC_MAIN_3,
                        C2Config::LEVEL_HEVC_MAIN_3_1, C2Config::LEVEL_HEVC_MAIN_4,
                        C2Config::LEVEL_HEVC_MAIN_4_1, C2Config::LEVEL_HEVC_MAIN_5,
                        C2Config::LEVEL_HEVC_MAIN_5_1, C2Config::LEVEL_HEVC_MAIN_5_2,
                    }),
                })
                .withSetter(EncProfileLevelSetter, mSize, mFrameRate, mBitrate)
                .build());
    }

    addParameter(
            DefineParam(mRequestSync, C2_PARAMKEY_REQUEST_SYNC_FRAME)
            .withDefault(new C2StreamRequestSyncFrameTuning::output(0u, C2_FALSE))
            .withFields({ C2F(mRequestSync, value).oneOf({ C2_FALSE, C2_TRUE }) })
            .withSetter(c2::Setter<decltype(*mRequestSync)>::NonStrictValueWithNoDeps)
            .build());

    addParameter(
            DefineParam(mSyncFramePeriod, C2_PARAMKEY_SYNC_FRAME_INTERVAL)
            .withDefault(new C2StreamSyncFrameIntervalTuning::output(0u, 1000000))
            .withFields({ C2F(mSyncFramePeriod, value).any() })
            .withSetter(c2::Setter<decltype(*mSyncFramePeriod)>::StrictValueWithNoDeps)
            .build());

    addParameter(
            DefineParam(mColorAspects, C2_PARAMKEY_COLOR_ASPECTS)
            .withDefault(new C2StreamColorAspectsInfo::input(
                    0u, C2Color::RANGE_UNSPECIFIED, C2Color::PRIMARIES_UNSPECIFIED,
                    C2Color::TRANSFER_UNSPECIFIED, C2Color::MATRIX_UNSPECIFIED))
            .withFields({
                C2F(mColorAspects, range).inRange(
                        C2Color::RANGE_UNSPECIFIED, C2Color::RANGE_OTHER),
                C2F(mColorAspects, primaries).inRange(
                        C2Color::PRIMARIES_UNSPECIFIED, C2Color::PRIMARIES_OTHER),
                C2F(mColorAspects, transfer).inRange(
                        C2Color::TRANSFER_UNSPECIFIED, C2Color::TRANSFER_OTHER),
                C2F(mColorAspects, matrix).inRange(
                        C2Color::MATRIX_UNSPECIFIED, C2Color::MATRIX_OTHER),
            })
            .withSetter(EncColorAspectsSetter)
            .build());

    addParameter(
            DefineParam(mCodedColorAspects, C2_PARAMKEY_VUI_COLOR_ASPECTS)
            .withDefault(new C2StreamColorAspectsInfo::output(
                    0u, C2Color::RANGE_UNSPECIFIED, C2Color::PRIMARIES_UNSPECIFIED,
                    C2Color::TRANSFER_UNSPECIFIED, C2Color::MATRIX_UNSPECIFIED))
            .withFields({
                C2F(mCodedColorAspects, range).inRange(
                        C2Color::RANGE_UNSPECIFIED, C2Color::RANGE_OTHER),
                C2F(mCodedColorAspects, primaries).inRange(
                        C2Color::PRIMARIES_UNSPECIFIED, C2Color::PRIMARIES_OTHER),
                C2F(mCodedColorAspects, transfer).inRange(
                        C2Color::TRANSFER_UNSPECIFIED, C2Color::TRANSFER_OTHER),
                C2F(mCodedColorAspects, matrix).inRange(
                        C2Color::MATRIX_UNSPECIFIED, C2Color::MATRIX_OTHER),
            })
            .withSetter(EncCodedColorAspectsSetter, mColorAspects)
            .build());

    addParameter(
            DefineParam(mPixelFormat, C2_PARAMKEY_PIXEL_FORMAT)
            .withConstValue(new C2StreamPixelFormatInfo::input(
                    0u, HAL_PIXEL_FORMAT_YCBCR_420_888))
            .build());
}

bool V4l2EncoderIntf::consumeRequestSyncFrame() {
    auto l = lock();
    if (mRequestSync && mRequestSync->value == C2_TRUE) {
        mRequestSync->value = C2_FALSE;
        return true;
    }
    return false;
}

////////////////////////////////////////////////////////////////////////////////

V4l2Encoder::V4l2Encoder(const std::shared_ptr<V4l2EncoderIntf>& intf, c2_node_id_t id)
    : c2::Component(std::make_shared<c2::ComponentInterface<V4l2EncoderIntf>>(
              encoderComponentName(intf->codec()), id, intf)),
      mEncIntf(intf) {}

V4l2Encoder::~V4l2Encoder() {
    closeV4l2();
}

bool V4l2Encoder::initV4l2() {
    if (mInitialized) {
        return true;
    }
    if (!mDev.open(kEncoderDevicePath)) {
        return false;
    }

    mWidth = std::max(mEncIntf->width(), 128u) & ~1u;
    mHeight = std::max(mEncIntf->height(), 128u) & ~1u;
    const uint32_t fourcc = encoderV4l2Fourcc(mEncIntf->codec());
    const uint32_t fps = std::clamp(
            static_cast<uint32_t>(std::lround(mEncIntf->frameRate())), 1u, 240u);
    const uint32_t bitrate = std::clamp(mEncIntf->bitrate(), kMinBitrate, kMaxBitrate);

    mDev.subscribeEvent(V4L2_EVENT_EOS);

    // Order expected by qcom-iris encoder: CAPTURE codec -> OUTPUT NV12 -> OUTPUT CROP.
    if (!mDev.setFormat(V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE, fourcc, mWidth, mHeight, 0,
                        &mCaptureLayout)) {
        closeV4l2();
        return false;
    }
    if (!mDev.setFormat(V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE, V4L2_PIX_FMT_NV12, mWidth, mHeight, 0,
                        &mOutputLayout)) {
        closeV4l2();
        return false;
    }

    v4l2_rect crop = { 0, 0, mWidth, mHeight };
    mDev.setSelection(V4L2_BUF_TYPE_VIDEO_OUTPUT, V4L2_SEL_TGT_CROP, crop);
    mDev.getFormat(V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE, &mCaptureLayout);

    mDev.setFrameRate(V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE, fps);
    mDev.setFrameRate(V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE, fps);

    // Rate control & bitstream controls (best-effort for portability across V4L2 drivers).
    mDev.setControl(V4L2_CID_MPEG_VIDEO_B_FRAMES, 0);
    const int32_t rcMode = (mEncIntf->bitrateMode() == C2Config::BITRATE_CONST)
            ? V4L2_MPEG_VIDEO_BITRATE_MODE_CBR
            : V4L2_MPEG_VIDEO_BITRATE_MODE_VBR;
    mDev.setControl(V4L2_CID_MPEG_VIDEO_BITRATE_MODE, rcMode);
    mDev.setControl(V4L2_CID_MPEG_VIDEO_BITRATE, static_cast<int32_t>(bitrate));
    mDev.setControl(V4L2_CID_MPEG_VIDEO_BITRATE_PEAK,
                    static_cast<int32_t>(std::min<uint64_t>(
                            static_cast<uint64_t>(bitrate) * 2, kMaxBitrate)));
    mAppliedBitrate = bitrate;

    int64_t syncUs = mEncIntf->syncFramePeriodUs();
    int32_t gopFrames = static_cast<int32_t>(fps);
    if (syncUs > 0) {
        double frames = (static_cast<double>(syncUs) / 1000000.0) * static_cast<double>(fps);
        gopFrames = std::clamp(static_cast<int32_t>(std::lround(frames)), 1, 600);
    }
    mDev.setControl(V4L2_CID_MPEG_VIDEO_GOP_SIZE, gopFrames);
    mDev.setControl(V4L2_CID_MPEG_VIDEO_HEADER_MODE,
                    V4L2_MPEG_VIDEO_HEADER_MODE_JOINED_WITH_1ST_FRAME);
    mDev.setControl(V4L2_CID_MPEG_VIDEO_PREPEND_SPSPPS_TO_IDR, 1);

    if (mEncIntf->codec() == EncoderCodec::AVC) {
        mDev.setControl(V4L2_CID_MPEG_VIDEO_H264_PROFILE, mapAvcProfile(mEncIntf->profile()));
    } else {
        mDev.setControl(V4L2_CID_MPEG_VIDEO_HEVC_PROFILE, V4L2_MPEG_VIDEO_HEVC_PROFILE_MAIN);
    }

    if (!mDev.reqBufsMmap(V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE, kEncoderCaptureBufCount,
                          &mCaptureBufs)) {
        closeV4l2();
        return false;
    }
    for (auto& mb : mCaptureBufs) {
        if (!mDev.qbuf(V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE, mb.index, 0, 0)) {
            closeV4l2();
            return false;
        }
        mb.queued = true;
    }
    if (!mDev.reqBufsMmap(V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE, kEncoderOutputBufCount,
                          &mOutputBufs)) {
        closeV4l2();
        return false;
    }

    if (!mDev.streamOn(V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE)) {
        closeV4l2();
        return false;
    }
    mCaptureStreaming = true;
    if (!mDev.streamOn(V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE)) {
        closeV4l2();
        return false;
    }
    mOutputStreaming = true;
    mInitialized = true;
    mCsdEmitted = false;

    ALOGI("Initialized V4L2 encoder %s: %ux%u (aligned %ux%u stride=%u) fps=%u bitrate=%u gop=%d",
          encoderComponentName(mEncIntf->codec()), mWidth, mHeight,
          mOutputLayout.width, mOutputLayout.height, mOutputLayout.bytesPerLine,
          fps, bitrate, gopFrames);
    return true;
}

void V4l2Encoder::closeV4l2() {
    if (mCaptureStreaming) {
        mDev.streamOff(V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE);
        mCaptureStreaming = false;
    }
    if (mOutputStreaming) {
        mDev.streamOff(V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE);
        mOutputStreaming = false;
    }
    mDev.releaseBufsMmap(V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE, &mCaptureBufs);
    mDev.releaseBufsMmap(V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE, &mOutputBufs);
    mDev.close();
    mInitialized = false;
    mCsdEmitted = false;
    mPendingFrames.clear();
}

c2_status_t V4l2Encoder::onInit() {
    // Defer V4L2 setup until the first frame so all MediaCodec.configure() parameters settle.
    mErrorSignalled = false;
    mCsdEmitted = false;
    return C2_OK;
}

c2_status_t V4l2Encoder::onStop() {
    closeV4l2();
    return C2_OK;
}

void V4l2Encoder::onReset() {
    closeV4l2();
    mErrorSignalled = false;
}

void V4l2Encoder::onRelease() {
    closeV4l2();
}

c2_status_t V4l2Encoder::onFlush() {
    closeV4l2();
    return C2_OK;
}

void V4l2Encoder::reclaimOutputBuffers() {
    if (!mOutputStreaming) {
        return;
    }
    while (true) {
        DequeuedBuffer dq = {};
        int rc = mDev.dqbuf(V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE, &dq);
        if (rc <= 0) {
            break;
        }
        if (dq.index < mOutputBufs.size()) {
            mOutputBufs[dq.index].queued = false;
        }
    }
}

int V4l2Encoder::findFreeOutputBuffer() {
    reclaimOutputBuffers();
    for (size_t i = 0; i < mOutputBufs.size(); ++i) {
        if (!mOutputBufs[i].queued) {
            return static_cast<int>(i);
        }
    }
    return -1;
}

void V4l2Encoder::deliverEncodedPacket(const DequeuedBuffer& dq,
                                       const std::shared_ptr<C2BlockPool>& pool,
                                       const std::unique_ptr<C2Work>* currentWork) {
    if (mPendingFrames.empty()) {
        ALOGV("Encoded packet arrived with no pending frame");
        return;
    }

    // Match by timestamp first, falling back to FIFO order.
    auto it = mPendingFrames.begin();
    for (; it != mPendingFrames.end(); ++it) {
        if (it->ptsUs == dq.timestampUs) {
            break;
        }
    }
    if (it == mPendingFrames.end()) {
        it = mPendingFrames.begin();
    }
    const uint64_t frameIndex = it->frameIndex;
    mPendingFrames.erase(it);

    const uint8_t* src = static_cast<const uint8_t*>(mCaptureBufs[dq.index].addr) + dq.dataOffset;
    const size_t size = dq.bytesUsed;

    std::shared_ptr<C2LinearBlock> block;
    C2MemoryUsage usage = { C2MemoryUsage::CPU_READ, C2MemoryUsage::CPU_WRITE };
    c2_status_t err = C2_BLOCKING;
    for (int tries = 0; tries < 100 && err == C2_BLOCKING; ++tries) {
        err = pool->fetchLinearBlock(static_cast<uint32_t>(size), usage, &block);
        if (err == C2_BLOCKING) {
            std::this_thread::sleep_for(std::chrono::milliseconds(2));
        }
    }
    if (err != C2_OK || !block) {
        ALOGE("fetchLinearBlock(%zu) failed: %d", size, err);
        return;
    }

    C2WriteView wview = block->map().get();
    if (wview.error() != C2_OK) {
        ALOGE("Linear block map failed: %d", wview.error());
        return;
    }
    std::memcpy(wview.data(), src, size);

    std::shared_ptr<C2Buffer> outBuf = createLinearBuffer(block, 0, size);
    const bool isKey = (dq.flags & V4L2_BUF_FLAG_KEYFRAME) != 0 || !mCsdEmitted;
    if (isKey) {
        outBuf->setInfo(std::make_shared<C2StreamPictureTypeMaskInfo::output>(
                0u, C2Config::SYNC_FRAME));
    }

    std::vector<uint8_t> csd;
    if (!mCsdEmitted) {
        const bool isHevc = (mEncIntf->codec() == EncoderCodec::HEVC);
        csd = extractAnnexBCsd(src, size, isHevc);
        if (!csd.empty()) {
            mCsdEmitted = true;
        }
    }

    auto fillWork = [outBuf, csd = std::move(csd)](const std::unique_ptr<C2Work>& w) {
        auto& worklet = w->worklets.front();
        worklet->output.flags = static_cast<C2FrameData::flags_t>(
                w->input.flags & C2FrameData::FLAG_END_OF_STREAM);
        worklet->output.ordinal = w->input.ordinal;
        worklet->output.buffers.clear();
        worklet->output.buffers.push_back(outBuf);
        if (!csd.empty()) {
            std::unique_ptr<C2StreamInitDataInfo::output> csdInfo =
                    C2StreamInitDataInfo::output::AllocUnique(csd.size(), 0u);
            if (csdInfo) {
                std::memcpy(csdInfo->m.value, csd.data(), csd.size());
                worklet->output.configUpdate.push_back(std::move(csdInfo));
            }
        }
        w->workletsProcessed = 1u;
        w->result = C2_OK;
    };

    if (currentWork && *currentWork &&
        (*currentWork)->input.ordinal.frameIndex.peeku() == frameIndex &&
        (*currentWork)->workletsProcessed == 0u) {
        fillWork(*currentWork);
    } else if (!finishPending(frameIndex, fillWork)) {
        ALOGV("Encoded frameIndex %" PRIu64 " had no pending work", frameIndex);
    }
}

bool V4l2Encoder::drainCaptureOnce(const std::shared_ptr<C2BlockPool>& pool,
                                   const std::unique_ptr<C2Work>* currentWork,
                                   bool* outGotLast) {
    if (!mCaptureStreaming) {
        return false;
    }
    DequeuedBuffer dq = {};
    int rc = mDev.dqbuf(V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE, &dq);
    if (rc == 0) {
        return false;
    }
    if (rc == -1) {
        if (outGotLast) *outGotLast = true;
        return false;
    }
    if (rc < 0) {
        return false;
    }
    if (dq.index < mCaptureBufs.size()) {
        mCaptureBufs[dq.index].queued = false;
    }

    const bool isLast = (dq.flags & V4L2_BUF_FLAG_LAST) != 0;
    if (dq.bytesUsed > 0 && !(dq.flags & V4L2_BUF_FLAG_ERROR) &&
        dq.index < mCaptureBufs.size()) {
        deliverEncodedPacket(dq, pool, currentWork);
    }

    if (!isLast && dq.index < mCaptureBufs.size()) {
        if (mDev.qbuf(V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE, dq.index, 0, 0)) {
            mCaptureBufs[dq.index].queued = true;
        }
    }
    if (outGotLast) {
        *outGotLast = isLast;
    }
    return true;
}

void V4l2Encoder::finishRemainingAsDropped() {
    while (!mPendingFrames.empty()) {
        uint64_t idx = mPendingFrames.front().frameIndex;
        mPendingFrames.pop_front();
        finishPending(idx, [](const std::unique_ptr<C2Work>& w) {
            auto& worklet = w->worklets.front();
            worklet->output.flags = C2FrameData::FLAG_DROP_FRAME;
            worklet->output.ordinal = w->input.ordinal;
            worklet->output.buffers.clear();
            w->workletsProcessed = 1u;
            w->result = C2_OK;
        });
    }
}

void V4l2Encoder::drainHardware(const std::shared_ptr<C2BlockPool>& pool,
                                const std::unique_ptr<C2Work>* currentWork) {
    if (!mInitialized || !mCaptureStreaming) {
        return;
    }
    mDev.encCmd(V4L2_ENC_CMD_STOP);

    auto deadline = std::chrono::steady_clock::now() + std::chrono::milliseconds(1500);
    bool gotLast = false;
    while (!gotLast && std::chrono::steady_clock::now() < deadline) {
        bool progressed = false;
        while (drainCaptureOnce(pool, currentWork, &gotLast)) {
            progressed = true;
            if (gotLast) break;
        }
        reclaimOutputBuffers();
        if (gotLast) {
            break;
        }
        if (!progressed) {
            int revents = mDev.pollEvents(POLLIN | POLLPRI, 25);
            if (revents < 0) {
                break;
            }
        }
    }
    finishRemainingAsDropped();
}

void V4l2Encoder::process(const std::unique_ptr<C2Work>& work,
                          const std::shared_ptr<C2BlockPool>& pool) {
    work->result = C2_OK;
    work->workletsProcessed = 0u;
    work->worklets.front()->output.flags = work->input.flags;
    work->worklets.front()->output.ordinal = work->input.ordinal;
    work->worklets.front()->output.buffers.clear();

    if (mErrorSignalled) {
        work->result = C2_CORRUPTED;
        work->workletsProcessed = 1u;
        return;
    }

    const bool eos = (work->input.flags & C2FrameData::FLAG_END_OF_STREAM) != 0;
    if (work->input.buffers.empty()) {
        if (eos) {
            drainHardware(pool, &work);
            work->worklets.front()->output.flags = C2FrameData::FLAG_END_OF_STREAM;
            work->workletsProcessed = 1u;
        } else {
            work->worklets.front()->output.flags = static_cast<C2FrameData::flags_t>(0);
            work->workletsProcessed = 1u;
        }
        return;
    }

    if (!mInitialized && !initV4l2()) {
        mErrorSignalled = true;
        work->result = C2_CORRUPTED;
        work->workletsProcessed = 1u;
        return;
    }

    // Apply dynamic runtime updates (bitrate / keyframe request).
    const uint32_t curBitrate = std::clamp(mEncIntf->bitrate(), kMinBitrate, kMaxBitrate);
    if (curBitrate != mAppliedBitrate) {
        mDev.setControl(V4L2_CID_MPEG_VIDEO_BITRATE, static_cast<int32_t>(curBitrate));
        mAppliedBitrate = curBitrate;
    }
    if (mEncIntf->consumeRequestSyncFrame()) {
        mDev.setControl(V4L2_CID_MPEG_VIDEO_FORCE_KEY_FRAME, 1);
    }

    const auto& inBuf = work->input.buffers[0];
    const auto& gblocks = inBuf->data().graphicBlocks();
    if (gblocks.empty()) {
        ALOGE("Encoder input work has no graphic blocks");
        work->result = C2_BAD_VALUE;
        work->workletsProcessed = 1u;
        return;
    }
    C2GraphicView inView = gblocks[0].map().get();
    if (inView.error() != C2_OK) {
        ALOGE("Failed to map encoder input graphic block: %d", inView.error());
        work->result = C2_CORRUPTED;
        work->workletsProcessed = 1u;
        return;
    }

    int outIdx = findFreeOutputBuffer();
    auto waitDeadline = std::chrono::steady_clock::now() + std::chrono::milliseconds(1000);
    while (outIdx < 0 && std::chrono::steady_clock::now() < waitDeadline) {
        bool gotLast = false;
        while (drainCaptureOnce(pool, &work, &gotLast)) {
            if (gotLast) break;
        }
        outIdx = findFreeOutputBuffer();
        if (outIdx < 0) {
            mDev.pollEvents(POLLOUT | POLLIN, 10);
            outIdx = findFreeOutputBuffer();
        }
    }
    if (outIdx < 0) {
        ALOGE("Timed out waiting for free V4L2 encoder OUTPUT buffer");
        work->result = C2_TIMED_OUT;
        work->workletsProcessed = 1u;
        return;
    }

    MmapBuffer& outMb = mOutputBufs[outIdx];
    uint8_t* dst = static_cast<uint8_t*>(outMb.addr);
    if (!convertGraphicViewToNv12(inView, mWidth, mHeight,
                                  mEncIntf->colorMatrix(), mEncIntf->colorRange(),
                                  dst, mOutputLayout)) {
        work->result = C2_BAD_VALUE;
        work->workletsProcessed = 1u;
        return;
    }

    const uint64_t frameIndex = work->input.ordinal.frameIndex.peeku();
    const uint64_t ptsUs = work->input.ordinal.timestamp.peeku();
    const uint32_t bytesUsed = mOutputLayout.sizeImage
            ? mOutputLayout.sizeImage
            : static_cast<uint32_t>(outMb.length);

    if (!mDev.qbuf(V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE, outMb.index, bytesUsed, ptsUs)) {
        mErrorSignalled = true;
        work->result = C2_CORRUPTED;
        work->workletsProcessed = 1u;
        return;
    }
    outMb.queued = true;
    mPendingFrames.push_back({ frameIndex, ptsUs });

    // Drain any ready encoded packets. If none yet and at least 2 frames are in flight,
    // wait briefly so packets flow smoothly without buffering up.
    bool gotLast = false;
    bool gotAny = false;
    while (drainCaptureOnce(pool, &work, &gotLast)) {
        gotAny = true;
        if (gotLast) break;
    }
    if (!gotAny && mPendingFrames.size() >= 2) {
        int revents = mDev.pollEvents(POLLIN, 15);
        if (revents > 0) {
            while (drainCaptureOnce(pool, &work, &gotLast)) {
                if (gotLast) break;
            }
        }
    }
    reclaimOutputBuffers();

    if (eos) {
        drainHardware(pool, &work);
        if (work->workletsProcessed == 0u) {
            work->worklets.front()->output.flags = C2FrameData::FLAG_END_OF_STREAM;
            work->workletsProcessed = 1u;
        } else {
            work->worklets.front()->output.flags = static_cast<C2FrameData::flags_t>(
                    work->worklets.front()->output.flags | C2FrameData::FLAG_END_OF_STREAM);
        }
    }
}

c2_status_t V4l2Encoder::drain(drain_mode_t /*mode*/,
                               const std::shared_ptr<C2BlockPool>& pool) {
    drainHardware(pool, nullptr);
    return C2_OK;
}

void V4l2Encoder::onPollReady(const std::shared_ptr<C2BlockPool>& pool) {
    if (!mInitialized) {
        return;
    }
    bool gotLast = false;
    while (drainCaptureOnce(pool, nullptr, &gotLast)) {
        if (gotLast) break;
    }
    reclaimOutputBuffers();
}

}  // namespace droidloom::v4l2c2
