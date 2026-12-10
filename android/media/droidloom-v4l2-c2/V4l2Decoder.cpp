/*
 * Copyright 2026 Denial OS / Droidloom Contributors
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 */

#define LOG_TAG "DroidloomV4l2Dec"

#include "V4l2Decoder.h"

#include <poll.h>
#include <system/graphics.h>
#include <unistd.h>

#include <algorithm>
#include <chrono>
#include <cinttypes>
#include <cstring>
#include <thread>

#include <log/log.h>
#include <media/stagefright/foundation/MediaDefs.h>

namespace droidloom::v4l2c2 {

namespace {

constexpr uint32_t kDefaultOutputDelay = 12;
constexpr uint32_t kMaxOutputDelay = 32;
constexpr uint32_t kMinInputBufferSize = 2 * 1024 * 1024;
constexpr uint32_t kOutputBufferCount = 8;

C2R SizeSetter(bool /*mayBlock*/,
               const C2InterfaceHelper::C2P<C2StreamPictureSizeInfo::output>& oldMe,
               C2InterfaceHelper::C2P<C2StreamPictureSizeInfo::output>& me) {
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

C2R MaxPictureSizeSetter(bool /*mayBlock*/,
                         C2InterfaceHelper::C2P<C2StreamMaxPictureSizeTuning::output>& me,
                         const C2InterfaceHelper::C2P<C2StreamPictureSizeInfo::output>& size) {
    me.set().width = std::min(std::max(me.v.width, size.v.width), 4096u);
    me.set().height = std::min(std::max(me.v.height, size.v.height), 4096u);
    return C2R::Ok();
}

C2R MaxInputSizeSetter(bool /*mayBlock*/,
                       C2InterfaceHelper::C2P<C2StreamMaxBufferSizeInfo::input>& me,
                       const C2InterfaceHelper::C2P<C2StreamMaxPictureSizeTuning::output>& maxSize) {
    uint32_t mbs = ((maxSize.v.width + 15) / 16) * ((maxSize.v.height + 15) / 16);
    me.set().value = std::max(mbs * 192u, kMinInputBufferSize);
    return C2R::Ok();
}

C2R ProfileLevelSetter(bool /*mayBlock*/,
                       C2InterfaceHelper::C2P<C2StreamProfileLevelInfo::input>& /*me*/,
                       const C2InterfaceHelper::C2P<C2StreamPictureSizeInfo::output>& /*size*/) {
    return C2R::Ok();
}

C2R DefaultColorAspectsSetter(
        bool /*mayBlock*/,
        C2InterfaceHelper::C2P<C2StreamColorAspectsTuning::output>& me) {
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

C2R CodedColorAspectsSetter(
        bool /*mayBlock*/,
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

C2R ColorAspectsSetter(
        bool /*mayBlock*/,
        C2InterfaceHelper::C2P<C2StreamColorAspectsInfo::output>& me,
        const C2InterfaceHelper::C2P<C2StreamColorAspectsTuning::output>& def,
        const C2InterfaceHelper::C2P<C2StreamColorAspectsInfo::input>& coded) {
    me.set().range = coded.v.range == RANGE_UNSPECIFIED ? def.v.range : coded.v.range;
    me.set().primaries =
            coded.v.primaries == PRIMARIES_UNSPECIFIED ? def.v.primaries : coded.v.primaries;
    me.set().transfer =
            coded.v.transfer == TRANSFER_UNSPECIFIED ? def.v.transfer : coded.v.transfer;
    me.set().matrix = coded.v.matrix == MATRIX_UNSPECIFIED ? def.v.matrix : coded.v.matrix;
    return C2R::Ok();
}

}  // namespace

const char* decoderComponentName(DecoderCodec codec) {
    switch (codec) {
        case DecoderCodec::AVC: return "c2.droidloom.avc.decoder";
        case DecoderCodec::HEVC: return "c2.droidloom.hevc.decoder";
        case DecoderCodec::VP9: return "c2.droidloom.vp9.decoder";
        case DecoderCodec::AV1: return "c2.droidloom.av1.decoder";
    }
}

const char* decoderMediaType(DecoderCodec codec) {
    switch (codec) {
        case DecoderCodec::AVC: return android::MEDIA_MIMETYPE_VIDEO_AVC;
        case DecoderCodec::HEVC: return android::MEDIA_MIMETYPE_VIDEO_HEVC;
        case DecoderCodec::VP9: return android::MEDIA_MIMETYPE_VIDEO_VP9;
        case DecoderCodec::AV1: return android::MEDIA_MIMETYPE_VIDEO_AV1;
    }
}

uint32_t decoderV4l2Fourcc(DecoderCodec codec) {
    switch (codec) {
        case DecoderCodec::AVC: return V4L2_PIX_FMT_H264;
        case DecoderCodec::HEVC: return V4L2_PIX_FMT_HEVC;
        case DecoderCodec::VP9: return V4L2_PIX_FMT_VP9;
        case DecoderCodec::AV1: return V4L2_PIX_FMT_AV1;
    }
}

V4l2DecoderIntf::V4l2DecoderIntf(const std::shared_ptr<C2ReflectorHelper>& reflector,
                                 DecoderCodec codec)
    : V4l2InterfaceBase(reflector,
                        decoderComponentName(codec),
                        C2Component::KIND_DECODER,
                        decoderMediaType(codec)),
      mCodec(codec) {
    addZeroPrivateBuffers();
    addZeroReferences();
    addZeroInputLatency();
    addZeroPipelineLatency();
    addNoTimeStretch();

    addParameter(
            DefineParam(mActualOutputDelay, C2_PARAMKEY_OUTPUT_DELAY)
            .withDefault(new C2PortActualDelayTuning::output(kDefaultOutputDelay))
            .withFields({ C2F(mActualOutputDelay, value).inRange(0, kMaxOutputDelay) })
            .withSetter(Setter<decltype(*mActualOutputDelay)>::StrictValueWithNoDeps)
            .build());

    addParameter(
            DefineParam(mAttrib, C2_PARAMKEY_COMPONENT_ATTRIBUTES)
            .withConstValue(new C2ComponentAttributesSetting(C2Component::ATTRIB_IS_TEMPORAL))
            .build());

    addParameter(
            DefineParam(mSize, C2_PARAMKEY_PICTURE_SIZE)
            .withDefault(new C2StreamPictureSizeInfo::output(0u, 320, 240))
            .withFields({
                C2F(mSize, width).inRange(64, 4096, 2),
                C2F(mSize, height).inRange(64, 4096, 2),
            })
            .withSetter(SizeSetter)
            .build());

    addParameter(
            DefineParam(mMaxSize, C2_PARAMKEY_MAX_PICTURE_SIZE)
            .withDefault(new C2StreamMaxPictureSizeTuning::output(0u, 320, 240))
            .withFields({
                C2F(mMaxSize, width).inRange(64, 4096, 2),
                C2F(mMaxSize, height).inRange(64, 4096, 2),
            })
            .withSetter(MaxPictureSizeSetter, mSize)
            .build());

    switch (codec) {
        case DecoderCodec::AVC:
            addParameter(
                    DefineParam(mProfileLevel, C2_PARAMKEY_PROFILE_LEVEL)
                    .withDefault(new C2StreamProfileLevelInfo::input(
                            0u, C2Config::PROFILE_AVC_CONSTRAINED_BASELINE,
                            C2Config::LEVEL_AVC_5_2))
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
                            C2Config::LEVEL_AVC_5_2, C2Config::LEVEL_AVC_6,
                            C2Config::LEVEL_AVC_6_1,
                        }),
                    })
                    .withSetter(ProfileLevelSetter, mSize)
                    .build());
            break;
        case DecoderCodec::HEVC:
            addParameter(
                    DefineParam(mProfileLevel, C2_PARAMKEY_PROFILE_LEVEL)
                    .withDefault(new C2StreamProfileLevelInfo::input(
                            0u, C2Config::PROFILE_HEVC_MAIN,
                            C2Config::LEVEL_HEVC_HIGH_5_1))
                    .withFields({
                        C2F(mProfileLevel, profile).oneOf({
                            C2Config::PROFILE_HEVC_MAIN,
                            C2Config::PROFILE_HEVC_MAIN_STILL,
                            C2Config::PROFILE_HEVC_MAIN_10,
                        }),
                        C2F(mProfileLevel, level).oneOf({
                            C2Config::LEVEL_HEVC_MAIN_1, C2Config::LEVEL_HEVC_MAIN_2,
                            C2Config::LEVEL_HEVC_MAIN_2_1, C2Config::LEVEL_HEVC_MAIN_3,
                            C2Config::LEVEL_HEVC_MAIN_3_1, C2Config::LEVEL_HEVC_MAIN_4,
                            C2Config::LEVEL_HEVC_MAIN_4_1, C2Config::LEVEL_HEVC_MAIN_5,
                            C2Config::LEVEL_HEVC_MAIN_5_1, C2Config::LEVEL_HEVC_MAIN_5_2,
                            C2Config::LEVEL_HEVC_MAIN_6, C2Config::LEVEL_HEVC_MAIN_6_1,
                            C2Config::LEVEL_HEVC_HIGH_4, C2Config::LEVEL_HEVC_HIGH_4_1,
                            C2Config::LEVEL_HEVC_HIGH_5, C2Config::LEVEL_HEVC_HIGH_5_1,
                            C2Config::LEVEL_HEVC_HIGH_5_2, C2Config::LEVEL_HEVC_HIGH_6,
                            C2Config::LEVEL_HEVC_HIGH_6_1,
                        }),
                    })
                    .withSetter(ProfileLevelSetter, mSize)
                    .build());
            break;
        case DecoderCodec::VP9:
            addParameter(
                    DefineParam(mProfileLevel, C2_PARAMKEY_PROFILE_LEVEL)
                    .withDefault(new C2StreamProfileLevelInfo::input(
                            0u, C2Config::PROFILE_VP9_0, C2Config::LEVEL_VP9_5))
                    .withFields({
                        C2F(mProfileLevel, profile).oneOf({
                            C2Config::PROFILE_VP9_0,
                            C2Config::PROFILE_VP9_2,
                        }),
                        C2F(mProfileLevel, level).oneOf({
                            C2Config::LEVEL_VP9_1, C2Config::LEVEL_VP9_1_1,
                            C2Config::LEVEL_VP9_2, C2Config::LEVEL_VP9_2_1,
                            C2Config::LEVEL_VP9_3, C2Config::LEVEL_VP9_3_1,
                            C2Config::LEVEL_VP9_4, C2Config::LEVEL_VP9_4_1,
                            C2Config::LEVEL_VP9_5, C2Config::LEVEL_VP9_5_1,
                            C2Config::LEVEL_VP9_5_2, C2Config::LEVEL_VP9_6,
                        }),
                    })
                    .withSetter(ProfileLevelSetter, mSize)
                    .build());
            break;
        case DecoderCodec::AV1:
            addParameter(
                    DefineParam(mProfileLevel, C2_PARAMKEY_PROFILE_LEVEL)
                    .withDefault(new C2StreamProfileLevelInfo::input(
                            0u, C2Config::PROFILE_AV1_0, C2Config::LEVEL_AV1_5_1))
                    .withFields({
                        C2F(mProfileLevel, profile).oneOf({
                            C2Config::PROFILE_AV1_0,
                        }),
                        C2F(mProfileLevel, level).oneOf({
                            C2Config::LEVEL_AV1_2, C2Config::LEVEL_AV1_2_1,
                            C2Config::LEVEL_AV1_3, C2Config::LEVEL_AV1_3_1,
                            C2Config::LEVEL_AV1_4, C2Config::LEVEL_AV1_4_1,
                            C2Config::LEVEL_AV1_5, C2Config::LEVEL_AV1_5_1,
                            C2Config::LEVEL_AV1_5_2, C2Config::LEVEL_AV1_6,
                            C2Config::LEVEL_AV1_6_1,
                        }),
                    })
                    .withSetter(ProfileLevelSetter, mSize)
                    .build());
            break;
    }

    addParameter(
            DefineParam(mMaxInputSize, C2_PARAMKEY_INPUT_MAX_BUFFER_SIZE)
            .withDefault(new C2StreamMaxBufferSizeInfo::input(0u, kMinInputBufferSize))
            .withFields({ C2F(mMaxInputSize, value).any() })
            .calculatedAs(MaxInputSizeSetter, mMaxSize)
            .build());

    auto defaultColorInfo = C2StreamColorInfo::output::AllocShared(
            { C2ChromaOffsetStruct::ITU_YUV_420_0() }, 0u, 8u, C2Color::YUV_420);
    reflector->addStructDescriptors<C2ChromaOffsetStruct>();
    addParameter(
            DefineParam(mColorInfo, C2_PARAMKEY_CODED_COLOR_INFO)
            .withConstValue(defaultColorInfo)
            .build());

    addParameter(
            DefineParam(mDefaultColorAspects, C2_PARAMKEY_DEFAULT_COLOR_ASPECTS)
            .withDefault(new C2StreamColorAspectsTuning::output(
                    0u, C2Color::RANGE_UNSPECIFIED, C2Color::PRIMARIES_UNSPECIFIED,
                    C2Color::TRANSFER_UNSPECIFIED, C2Color::MATRIX_UNSPECIFIED))
            .withFields({
                C2F(mDefaultColorAspects, range).inRange(
                        C2Color::RANGE_UNSPECIFIED, C2Color::RANGE_OTHER),
                C2F(mDefaultColorAspects, primaries).inRange(
                        C2Color::PRIMARIES_UNSPECIFIED, C2Color::PRIMARIES_OTHER),
                C2F(mDefaultColorAspects, transfer).inRange(
                        C2Color::TRANSFER_UNSPECIFIED, C2Color::TRANSFER_OTHER),
                C2F(mDefaultColorAspects, matrix).inRange(
                        C2Color::MATRIX_UNSPECIFIED, C2Color::MATRIX_OTHER),
            })
            .withSetter(DefaultColorAspectsSetter)
            .build());

    addParameter(
            DefineParam(mCodedColorAspects, C2_PARAMKEY_VUI_COLOR_ASPECTS)
            .withDefault(new C2StreamColorAspectsInfo::input(
                    0u, C2Color::RANGE_LIMITED, C2Color::PRIMARIES_UNSPECIFIED,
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
            .withSetter(CodedColorAspectsSetter)
            .build());

    addParameter(
            DefineParam(mColorAspects, C2_PARAMKEY_COLOR_ASPECTS)
            .withDefault(new C2StreamColorAspectsInfo::output(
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
            .withSetter(ColorAspectsSetter, mDefaultColorAspects, mCodedColorAspects)
            .build());

    addParameter(
            DefineParam(mPixelFormat, C2_PARAMKEY_PIXEL_FORMAT)
            .withConstValue(new C2StreamPixelFormatInfo::output(
                    0u, HAL_PIXEL_FORMAT_YCBCR_420_888))
            .build());
}

void V4l2DecoderIntf::setPictureSize(uint32_t w, uint32_t h) {
    C2StreamPictureSizeInfo::output size(0u, w, h);
    std::vector<std::unique_ptr<C2SettingResult>> failures;
    config({ &size }, C2_MAY_BLOCK, &failures);
}

////////////////////////////////////////////////////////////////////////////////

V4l2Decoder::V4l2Decoder(const std::shared_ptr<V4l2DecoderIntf>& intf, c2_node_id_t id)
    : V4l2Component(std::make_shared<V4l2ComponentInterface<V4l2DecoderIntf>>(
              decoderComponentName(intf->codec()), id, intf)),
      mDecIntf(intf) {}

V4l2Decoder::~V4l2Decoder() {
    closeV4l2();
}

bool V4l2Decoder::initV4l2() {
    if (mInitialized) {
        return true;
    }
    if (!mDev.open(kDecoderDevicePath)) {
        return false;
    }
    const uint32_t fourcc = decoderV4l2Fourcc(mDecIntf->codec());
    const uint32_t initW = std::max(mDecIntf->width(), 320u);
    const uint32_t initH = std::max(mDecIntf->height(), 240u);

    mDev.subscribeEvent(V4L2_EVENT_SOURCE_CHANGE);
    mDev.subscribeEvent(V4L2_EVENT_EOS);

    if (!mDev.setFormat(V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE, fourcc, initW, initH,
                        kMinInputBufferSize, &mOutputLayout)) {
        closeV4l2();
        return false;
    }
    if (!mDev.reqBufsMmap(V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE, kOutputBufferCount, &mOutputBufs)) {
        closeV4l2();
        return false;
    }
    if (!mDev.streamOn(V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE)) {
        closeV4l2();
        return false;
    }
    mOutputStreaming = true;
    mCaptureStreaming = false;
    mCaptureConfigured = false;
    mInitialized = true;
    ALOGI("Initialized V4L2 decoder %s (fourcc=0x%x, init=%ux%u, outBufs=%zu)",
          decoderComponentName(mDecIntf->codec()), fourcc, initW, initH, mOutputBufs.size());
    return true;
}

void V4l2Decoder::closeV4l2() {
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
    mCaptureConfigured = false;
    mInFlightIndices.clear();
}

bool V4l2Decoder::setupCaptureQueue() {
    if (mCaptureStreaming) {
        mDev.streamOff(V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE);
        mCaptureStreaming = false;
    }
    mDev.releaseBufsMmap(V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE, &mCaptureBufs);

    PlaneLayout current = {};
    if (!mDev.getFormat(V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE, &current)) {
        return false;
    }
    uint32_t targetFmt = V4L2_PIX_FMT_NV12;
    if (current.pixelFormat == V4L2_PIX_FMT_P010 || current.pixelFormat == V4L2_PIX_FMT_QC10C) {
        if (mDev.supportsFormat(V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE, V4L2_PIX_FMT_P010)) {
            targetFmt = V4L2_PIX_FMT_P010;
        }
    }

    if (!mDev.setFormat(V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE, targetFmt,
                        current.width, current.height, 0, &mCaptureLayout)) {
        return false;
    }

    v4l2_rect crop = {};
    if (mDev.getSelection(V4L2_BUF_TYPE_VIDEO_CAPTURE, V4L2_SEL_TGT_COMPOSE, &crop) &&
        crop.width > 0 && crop.height > 0) {
        mCaptureLayout.cropLeft = static_cast<uint32_t>(std::max(crop.left, 0));
        mCaptureLayout.cropTop = static_cast<uint32_t>(std::max(crop.top, 0));
        mCaptureLayout.cropWidth = crop.width;
        mCaptureLayout.cropHeight = crop.height;
    } else {
        mCaptureLayout.cropLeft = 0;
        mCaptureLayout.cropTop = 0;
        mCaptureLayout.cropWidth = mCaptureLayout.width;
        mCaptureLayout.cropHeight = mCaptureLayout.height;
    }

    int32_t minBufs = 6;
    if (mDev.getControl(V4L2_CID_MIN_BUFFERS_FOR_CAPTURE, &minBufs) && minBufs > 0) {
        mMinCaptureBufs = static_cast<uint32_t>(minBufs);
    } else {
        mMinCaptureBufs = 6;
    }
    const uint32_t capCount = std::min(std::max(mMinCaptureBufs + 4u, 8u), 24u);

    if (!mDev.reqBufsMmap(V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE, capCount, &mCaptureBufs)) {
        return false;
    }
    for (auto& mb : mCaptureBufs) {
        if (!mDev.qbuf(V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE, mb.index, 0, 0)) {
            return false;
        }
        mb.queued = true;
    }
    if (!mDev.streamOn(V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE)) {
        return false;
    }
    mCaptureStreaming = true;
    mCaptureConfigured = true;
    ALOGI("V4L2 decoder capture configured: fmt=0x%x aligned=%ux%u stride=%u crop=%ux%u bufs=%zu",
          mCaptureLayout.pixelFormat, mCaptureLayout.width, mCaptureLayout.height,
          mCaptureLayout.bytesPerLine, mCaptureLayout.cropWidth, mCaptureLayout.cropHeight,
          mCaptureBufs.size());
    return true;
}

c2_status_t V4l2Decoder::onInit() {
    mErrorSignalled = false;
    mReportedWidth = 0;
    mReportedHeight = 0;
    mCsdPending.clear();
    mCsdSaved.clear();
    mNeedCsdPrepend = false;
    return initV4l2() ? C2_OK : C2_CORRUPTED;
}

c2_status_t V4l2Decoder::onStop() {
    closeV4l2();
    mCsdPending.clear();
    return C2_OK;
}

void V4l2Decoder::onReset() {
    closeV4l2();
    mCsdPending.clear();
    mCsdSaved.clear();
    mNeedCsdPrepend = false;
    mErrorSignalled = false;
}

void V4l2Decoder::onRelease() {
    closeV4l2();
}

c2_status_t V4l2Decoder::onFlush() {
    if (!mInitialized) {
        return C2_OK;
    }
    if (mCaptureStreaming) {
        mDev.streamOff(V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE);
        mCaptureStreaming = false;
    }
    if (mOutputStreaming) {
        mDev.streamOff(V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE);
        mOutputStreaming = false;
    }
    for (auto& mb : mOutputBufs) {
        mb.queued = false;
    }
    for (auto& mb : mCaptureBufs) {
        mb.queued = false;
    }
    mInFlightIndices.clear();
    mCsdPending.clear();
    mNeedCsdPrepend = !mCsdSaved.empty();

    if (!mDev.streamOn(V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE)) {
        return C2_CORRUPTED;
    }
    mOutputStreaming = true;

    if (mCaptureConfigured && !mCaptureBufs.empty()) {
        for (auto& mb : mCaptureBufs) {
            if (!mDev.qbuf(V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE, mb.index, 0, 0)) {
                return C2_CORRUPTED;
            }
            mb.queued = true;
        }
        if (!mDev.streamOn(V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE)) {
            return C2_CORRUPTED;
        }
        mCaptureStreaming = true;
    }
    return C2_OK;
}

void V4l2Decoder::reclaimOutputBuffers() {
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

int V4l2Decoder::findFreeOutputBuffer() {
    reclaimOutputBuffers();
    for (size_t i = 0; i < mOutputBufs.size(); ++i) {
        if (!mOutputBufs[i].queued) {
            return static_cast<int>(i);
        }
    }
    return -1;
}

bool V4l2Decoder::handleEvents(const std::shared_ptr<C2BlockPool>& pool,
                               const std::unique_ptr<C2Work>* currentWork) {
    bool handled = false;
    v4l2_event ev = {};
    while (mDev.dequeueEvent(&ev)) {
        if (ev.type == V4L2_EVENT_SOURCE_CHANGE &&
            (ev.u.src_change.changes & V4L2_EVENT_SRC_CH_RESOLUTION)) {
            // Drain any remaining frames from the old capture queue before reconfiguring.
            if (mCaptureStreaming) {
                bool gotLast = false;
                while (drainCaptureOnce(pool, currentWork, &gotLast)) {
                    if (gotLast) {
                        break;
                    }
                }
            }
            if (!setupCaptureQueue()) {
                ALOGE("Failed to configure capture queue on SOURCE_CHANGE");
                mErrorSignalled = true;
                return false;
            }
            handled = true;
        }
    }
    return handled;
}

void V4l2Decoder::deliverDecodedFrame(const DequeuedBuffer& dq,
                                      const std::shared_ptr<C2BlockPool>& pool,
                                      const std::unique_ptr<C2Work>* currentWork) {
    const uint64_t frameIndex = dq.timestampUs;
    mInFlightIndices.erase(frameIndex);

    const uint32_t outW = mCaptureLayout.cropWidth ? mCaptureLayout.cropWidth : mCaptureLayout.width;
    const uint32_t outH = mCaptureLayout.cropHeight ? mCaptureLayout.cropHeight : mCaptureLayout.height;
    const bool isP010 = (mCaptureLayout.pixelFormat == V4L2_PIX_FMT_P010);
    const uint32_t halFmt = isP010 ? HAL_PIXEL_FORMAT_YCBCR_P010 : HAL_PIXEL_FORMAT_YCBCR_420_888;

    std::shared_ptr<C2GraphicBlock> block;
    C2MemoryUsage usage = { C2MemoryUsage::CPU_READ, C2MemoryUsage::CPU_WRITE };
    c2_status_t err = C2_BLOCKING;
    for (int tries = 0; tries < 250 && err == C2_BLOCKING; ++tries) {
        err = pool->fetchGraphicBlock(outW, outH, halFmt, usage, &block);
        if (err == C2_BLOCKING) {
            std::this_thread::sleep_for(std::chrono::milliseconds(2));
        }
    }
    if (err != C2_OK && isP010) {
        // Fallback to 8-bit YUV420 if P010 allocation is unsupported by consumer.
        err = pool->fetchGraphicBlock(outW, outH, HAL_PIXEL_FORMAT_YCBCR_420_888, usage, &block);
    }
    if (err != C2_OK || !block) {
        ALOGE("fetchGraphicBlock(%ux%u, fmt=0x%x) failed: %d", outW, outH, halFmt, err);
        return;
    }

    C2GraphicView view = block->map().get();
    const uint8_t* src = static_cast<const uint8_t*>(mCaptureBufs[dq.index].addr) + dq.dataOffset;
    bool ok = isP010 ? copyP010ToGraphicView(src, mCaptureLayout, &view)
                     : copyNv12ToGraphicView(src, mCaptureLayout, &view);
    if (!ok) {
        ALOGE("Failed to copy decoded frame into C2GraphicBlock");
        return;
    }

    bool sizeChanged = (outW != mReportedWidth || outH != mReportedHeight);
    if (sizeChanged) {
        mReportedWidth = outW;
        mReportedHeight = outH;
        mDecIntf->setPictureSize(outW, outH);
    }

    std::shared_ptr<C2Buffer> outBuf = createGraphicBuffer(block, C2Rect(outW, outH));
    auto colorAspects = mDecIntf->colorAspects();
    if (colorAspects) {
        outBuf->setInfo(colorAspects);
    }

    auto fillWork = [outBuf, sizeChanged, outW, outH](const std::unique_ptr<C2Work>& w) {
        auto& worklet = w->worklets.front();
        worklet->output.flags = static_cast<C2FrameData::flags_t>(
                w->input.flags & C2FrameData::FLAG_END_OF_STREAM);
        worklet->output.ordinal = w->input.ordinal;
        worklet->output.buffers.clear();
        worklet->output.buffers.push_back(outBuf);
        if (sizeChanged) {
            worklet->output.configUpdate.push_back(
                    std::make_unique<C2StreamPictureSizeInfo::output>(0u, outW, outH));
        }
        w->workletsProcessed = 1u;
        w->result = C2_OK;
    };

    if (currentWork && *currentWork &&
        (*currentWork)->input.ordinal.frameIndex.peeku() == frameIndex &&
        (*currentWork)->workletsProcessed == 0u) {
        fillWork(*currentWork);
    } else if (!finishPending(frameIndex, fillWork)) {
        ALOGV("Decoded frameIndex %" PRIu64 " had no pending work (flushed/dropped)", frameIndex);
    }
}

bool V4l2Decoder::drainCaptureOnce(const std::shared_ptr<C2BlockPool>& pool,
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
        deliverDecodedFrame(dq, pool, currentWork);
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

void V4l2Decoder::finishRemainingAsDropped() {
    auto indices = mInFlightIndices;
    mInFlightIndices.clear();
    for (uint64_t idx : indices) {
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

void V4l2Decoder::drainHardware(const std::shared_ptr<C2BlockPool>& pool,
                                const std::unique_ptr<C2Work>* currentWork) {
    if (!mInitialized || !mOutputStreaming) {
        return;
    }
    mDev.decCmd(V4L2_DEC_CMD_STOP);

    auto deadline = std::chrono::steady_clock::now() + std::chrono::milliseconds(1500);
    bool gotLast = false;
    while (!gotLast && std::chrono::steady_clock::now() < deadline) {
        handleEvents(pool, currentWork);
        bool progressed = false;
        while (drainCaptureOnce(pool, currentWork, &gotLast)) {
            progressed = true;
            if (gotLast) {
                break;
            }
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

    // Restart decoder state after EOS drain so it stays usable after flush.
    if (mCaptureStreaming) {
        for (auto& mb : mCaptureBufs) {
            if (!mb.queued) {
                if (mDev.qbuf(V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE, mb.index, 0, 0)) {
                    mb.queued = true;
                }
            }
        }
        mDev.decCmd(V4L2_DEC_CMD_START);
    }
}

void V4l2Decoder::process(const std::unique_ptr<C2Work>& work,
                          const std::shared_ptr<C2BlockPool>& pool) {
    work->result = C2_OK;
    work->workletsProcessed = 0u;
    work->worklets.front()->output.flags = work->input.flags;
    work->worklets.front()->output.ordinal = work->input.ordinal;
    work->worklets.front()->output.buffers.clear();

    if (mErrorSignalled || (!mInitialized && !initV4l2())) {
        work->result = C2_CORRUPTED;
        work->workletsProcessed = 1u;
        return;
    }

    const bool eos = (work->input.flags & C2FrameData::FLAG_END_OF_STREAM) != 0;
    const bool isCsd = (work->input.flags & C2FrameData::FLAG_CODEC_CONFIG) != 0;

    std::vector<uint8_t> inputData;
    if (!work->input.buffers.empty()) {
        const auto& buf = work->input.buffers[0];
        const auto& blocks = buf->data().linearBlocks();
        if (!blocks.empty()) {
            C2ReadView rview = blocks[0].map().get();
            if (rview.error() == C2_OK && rview.capacity() > 0) {
                inputData.assign(rview.data(), rview.data() + rview.capacity());
            }
        }
    }

    if (isCsd) {
        // Only H.264/HEVC carry in-band Annex-B parameter sets in FLAG_CODEC_CONFIG.
        // VP9 WebM CodecPrivate and AV1 av1C boxes are container metadata and must not
        // be prepended to bitstream frames.
        const bool isAnnexBCodec = (mDecIntf->codec() == DecoderCodec::AVC ||
                                    mDecIntf->codec() == DecoderCodec::HEVC);
        if (isAnnexBCodec && !inputData.empty()) {
            mCsdPending.insert(mCsdPending.end(), inputData.begin(), inputData.end());
            mCsdSaved.insert(mCsdSaved.end(), inputData.begin(), inputData.end());
            mNeedCsdPrepend = false;
        }
        work->worklets.front()->output.flags = static_cast<C2FrameData::flags_t>(0);
        work->workletsProcessed = 1u;
        return;
    }

    if (inputData.empty()) {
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

    // Prepend buffered CSD to the first real frame (or first frame after flush).
    std::vector<uint8_t> payload;
    if (!mCsdPending.empty()) {
        payload.reserve(mCsdPending.size() + inputData.size());
        payload.insert(payload.end(), mCsdPending.begin(), mCsdPending.end());
        payload.insert(payload.end(), inputData.begin(), inputData.end());
        mCsdPending.clear();
    } else if (mNeedCsdPrepend && !mCsdSaved.empty() &&
               (mDecIntf->codec() == DecoderCodec::AVC ||
                mDecIntf->codec() == DecoderCodec::HEVC)) {
        payload.reserve(mCsdSaved.size() + inputData.size());
        payload.insert(payload.end(), mCsdSaved.begin(), mCsdSaved.end());
        payload.insert(payload.end(), inputData.begin(), inputData.end());
        mNeedCsdPrepend = false;
    } else {
        payload = std::move(inputData);
    }

    // Wait for a free V4L2 OUTPUT slot while draining ready CAPTURE frames & events.
    int outIdx = findFreeOutputBuffer();
    auto waitDeadline = std::chrono::steady_clock::now() + std::chrono::milliseconds(1000);
    while (outIdx < 0 && std::chrono::steady_clock::now() < waitDeadline) {
        handleEvents(pool, &work);
        bool gotLast = false;
        while (drainCaptureOnce(pool, &work, &gotLast)) {
            if (gotLast) break;
        }
        outIdx = findFreeOutputBuffer();
        if (outIdx < 0) {
            mDev.pollEvents(POLLOUT | POLLIN | POLLPRI, 10);
            outIdx = findFreeOutputBuffer();
        }
    }
    if (outIdx < 0) {
        ALOGE("Timed out waiting for free V4L2 decoder OUTPUT buffer");
        work->result = C2_TIMED_OUT;
        work->workletsProcessed = 1u;
        return;
    }

    MmapBuffer& outMb = mOutputBufs[outIdx];
    const size_t copyLen = std::min(payload.size(), outMb.length);
    std::memcpy(outMb.addr, payload.data(), copyLen);

    const uint64_t frameIndex = work->input.ordinal.frameIndex.peeku();
    if (!mDev.qbuf(V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE, outMb.index,
                   static_cast<uint32_t>(copyLen), frameIndex)) {
        mErrorSignalled = true;
        work->result = C2_CORRUPTED;
        work->workletsProcessed = 1u;
        return;
    }
    outMb.queued = true;
    mInFlightIndices.insert(frameIndex);

    // Wait briefly for initial SOURCE_CHANGE right after the first frame is queued.
    if (!mCaptureConfigured) {
        int revents = mDev.pollEvents(POLLPRI | POLLIN, 30);
        if (revents > 0) {
            handleEvents(pool, &work);
        }
    } else {
        handleEvents(pool, &work);
    }

    // Drain any immediately ready decoded frames.
    bool gotLast = false;
    while (drainCaptureOnce(pool, &work, &gotLast)) {
        if (gotLast) break;
    }
    reclaimOutputBuffers();

    // If too many frames are in flight, wait briefly for at least one frame to emerge
    // so pipeline backpressure stays bounded.
    if (mCaptureConfigured && mInFlightIndices.size() >= mMinCaptureBufs + 2u) {
        int revents = mDev.pollEvents(POLLIN | POLLPRI, 20);
        if (revents > 0) {
            handleEvents(pool, &work);
            while (drainCaptureOnce(pool, &work, &gotLast)) {
                if (gotLast) break;
            }
        }
    }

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

c2_status_t V4l2Decoder::drain(drain_mode_t /*mode*/,
                               const std::shared_ptr<C2BlockPool>& pool) {
    drainHardware(pool, nullptr);
    return C2_OK;
}

void V4l2Decoder::onPollReady(const std::shared_ptr<C2BlockPool>& pool) {
    if (!mInitialized) {
        return;
    }
    handleEvents(pool, nullptr);
    bool gotLast = false;
    while (drainCaptureOnce(pool, nullptr, &gotLast)) {
        if (gotLast) break;
    }
    reclaimOutputBuffers();
}

}  // namespace droidloom::v4l2c2
