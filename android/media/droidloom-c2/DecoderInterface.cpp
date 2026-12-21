/*
 * Copyright 2026 Denial OS / Droidloom Contributors
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 */

#define LOG_TAG "DroidloomC2Decoder"

#include "DecoderInterface.h"

#include <system/graphics.h>

#include <algorithm>

#include <media/stagefright/foundation/MediaDefs.h>

namespace droidloom::c2 {

namespace {

constexpr uint32_t kDefaultOutputDelay = 12;
constexpr uint32_t kMaxOutputDelay = 32;
constexpr uint32_t kMinInputBufferSize = 2 * 1024 * 1024;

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

DecoderIntf::DecoderIntf(const std::shared_ptr<C2ReflectorHelper>& reflector,
                         DecoderCodec codec)
    : InterfaceBase(reflector,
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

void DecoderIntf::setPictureSize(uint32_t w, uint32_t h) {
    C2StreamPictureSizeInfo::output size(0u, w, h);
    std::vector<std::unique_ptr<C2SettingResult>> failures;
    config({ &size }, C2_MAY_BLOCK, &failures);
}

void DecoderIntf::setOutputDelay(uint32_t frames) {
    C2PortActualDelayTuning::output delay(std::min(frames, kMaxOutputDelay));
    std::vector<std::unique_ptr<C2SettingResult>> failures;
    config({ &delay }, C2_MAY_BLOCK, &failures);
}

void DecoderIntf::setCodedColorAspects(const C2StreamColorAspectsInfo::input& aspects) {
    C2StreamColorAspectsInfo::input coded = aspects;
    std::vector<std::unique_ptr<C2SettingResult>> failures;
    config({ &coded }, C2_MAY_BLOCK, &failures);
}

}  // namespace droidloom::c2
