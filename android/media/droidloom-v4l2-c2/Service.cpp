/*
 * Copyright 2026 Denial OS / Droidloom Contributors
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 */

#define LOG_TAG "android.hardware.media.c2-service.droidloom"

#include <signal.h>

#include <algorithm>
#include <atomic>
#include <cstring>
#include <functional>
#include <map>
#include <memory>
#include <string>
#include <vector>

#include <android/binder_manager.h>
#include <android/binder_process.h>
#include <codec2/aidl/ComponentStore.h>
#include <log/log.h>
#include <util/C2InterfaceHelper.h>
#include <C2Component.h>
#include <C2Config.h>

#include "V4l2Decoder.h"
#include "V4l2Device.h"
#include "V4l2Encoder.h"

namespace droidloom::v4l2c2 {

namespace {

constexpr int kBinderThreadCount = 8;
constexpr C2Component::rank_t kHardwareCodecRank = 0x100;

struct ComponentEntry {
    std::shared_ptr<const C2Component::Traits> traits;
    std::function<std::shared_ptr<C2Component>(c2_node_id_t)> makeComponent;
    std::function<std::shared_ptr<C2ComponentInterface>(c2_node_id_t)> makeInterface;
};

class DroidloomV4l2Store : public C2ComponentStore {
public:
    DroidloomV4l2Store()
        : mReflector(std::make_shared<C2ReflectorHelper>()),
          mInterface(mReflector) {
        registerSupportedCodecs();
    }

    ~DroidloomV4l2Store() override = default;

    C2String getName() const override { return "default"; }

    c2_status_t createComponent(C2String name,
                                std::shared_ptr<C2Component>* const component) override {
        auto it = mEntries.find(name);
        if (it == mEntries.end()) {
            return C2_NOT_FOUND;
        }
        *component = it->second.makeComponent(mNextNodeId.fetch_add(1));
        return *component ? C2_OK : C2_NO_MEMORY;
    }

    c2_status_t createInterface(C2String name,
                                std::shared_ptr<C2ComponentInterface>* const interface) override {
        auto it = mEntries.find(name);
        if (it == mEntries.end()) {
            return C2_NOT_FOUND;
        }
        *interface = it->second.makeInterface(mNextNodeId.fetch_add(1));
        return *interface ? C2_OK : C2_NO_MEMORY;
    }

    std::vector<std::shared_ptr<const C2Component::Traits>> listComponents() override {
        std::vector<std::shared_ptr<const C2Component::Traits>> list;
        list.reserve(mEntries.size());
        for (const auto& kv : mEntries) {
            list.push_back(kv.second.traits);
        }
        return list;
    }

    c2_status_t copyBuffer(std::shared_ptr<C2GraphicBuffer> /*src*/,
                           std::shared_ptr<C2GraphicBuffer> /*dst*/) override {
        return C2_OMITTED;
    }

    c2_status_t query_sm(const std::vector<C2Param*>& stackParams,
                         const std::vector<C2Param::Index>& heapParamIndices,
                         std::vector<std::unique_ptr<C2Param>>* const heapParams) const override {
        return mInterface.query(stackParams, heapParamIndices, C2_MAY_BLOCK, heapParams);
    }

    c2_status_t config_sm(const std::vector<C2Param*>& params,
                          std::vector<std::unique_ptr<C2SettingResult>>* const failures) override {
        return mInterface.config(params, C2_MAY_BLOCK, failures);
    }

    std::shared_ptr<C2ParamReflector> getParamReflector() const override {
        return mReflector;
    }

    c2_status_t querySupportedParams_nb(
            std::vector<std::shared_ptr<C2ParamDescriptor>>* const params) const override {
        return mInterface.querySupportedParams(params);
    }

    c2_status_t querySupportedValues_sm(
            std::vector<C2FieldSupportedValuesQuery>& fields) const override {
        return mInterface.querySupportedValues(fields, C2_MAY_BLOCK);
    }

private:
    class StoreInterface : public C2InterfaceHelper {
    public:
        explicit StoreInterface(const std::shared_ptr<C2ReflectorHelper>& helper)
            : C2InterfaceHelper(helper) {
            setDerivedInstance(this);

            addParameter(
                    DefineParam(mIonUsageInfo, "ion-usage")
                    .withDefault(new C2StoreIonUsageInfo())
                    .withFields({
                        C2F(mIonUsageInfo, usage).flags(
                                { C2MemoryUsage::CPU_READ | C2MemoryUsage::CPU_WRITE }),
                        C2F(mIonUsageInfo, capacity).inRange(0, UINT32_MAX, 1024),
                        C2F(mIonUsageInfo, heapMask).any(),
                        C2F(mIonUsageInfo, allocFlags).flags({}),
                        C2F(mIonUsageInfo, minAlignment).equalTo(0),
                    })
                    .withSetter(SetIonUsage)
                    .build());

            addParameter(
                    DefineParam(mDmaBufUsageInfo, "dmabuf-usage")
                    .withDefault(C2StoreDmaBufUsageInfo::AllocShared(128))
                    .withFields({
                        C2F(mDmaBufUsageInfo, m.usage).flags(
                                { C2MemoryUsage::CPU_READ | C2MemoryUsage::CPU_WRITE }),
                        C2F(mDmaBufUsageInfo, m.capacity).inRange(0, UINT32_MAX, 1024),
                        C2F(mDmaBufUsageInfo, m.allocFlags).flags({}),
                        C2F(mDmaBufUsageInfo, m.heapName).any(),
                    })
                    .withSetter(SetDmaBufUsage)
                    .build());
        }

    private:
        static C2R SetIonUsage(bool /*mayBlock*/, C2P<C2StoreIonUsageInfo>& me) {
            me.set().heapMask = ~0u;
            me.set().allocFlags = 0;
            me.set().minAlignment = 0;
            return C2R::Ok();
        }

        static C2R SetDmaBufUsage(bool /*mayBlock*/, C2P<C2StoreDmaBufUsageInfo>& me) {
            std::strncpy(me.set().m.heapName, "system", me.v.flexCount());
            me.set().m.allocFlags = 0;
            return C2R::Ok();
        }

        std::shared_ptr<C2StoreIonUsageInfo> mIonUsageInfo;
        std::shared_ptr<C2StoreDmaBufUsageInfo> mDmaBufUsageInfo;
    };

    void addDecoder(DecoderCodec codec) {
        auto traits = std::make_shared<C2Component::Traits>();
        traits->name = decoderComponentName(codec);
        traits->domain = C2Component::DOMAIN_VIDEO;
        traits->kind = C2Component::KIND_DECODER;
        traits->rank = kHardwareCodecRank;
        traits->mediaType = decoderMediaType(codec);
        traits->owner = "default";

        auto reflector = mReflector;
        ComponentEntry entry;
        entry.traits = traits;
        entry.makeComponent = [reflector, codec](c2_node_id_t id) {
            auto intf = std::make_shared<V4l2DecoderIntf>(reflector, codec);
            return std::make_shared<V4l2Decoder>(intf, id);
        };
        entry.makeInterface = [reflector, codec](c2_node_id_t id) {
            auto intf = std::make_shared<V4l2DecoderIntf>(reflector, codec);
            return std::make_shared<V4l2ComponentInterface<V4l2DecoderIntf>>(
                    decoderComponentName(codec), id, intf);
        };
        ALOGI("Registered hardware decoder: %s (%s)", traits->name.c_str(),
              traits->mediaType.c_str());
        mEntries.emplace(traits->name, std::move(entry));
    }

    void addEncoder(EncoderCodec codec) {
        auto traits = std::make_shared<C2Component::Traits>();
        traits->name = encoderComponentName(codec);
        traits->domain = C2Component::DOMAIN_VIDEO;
        traits->kind = C2Component::KIND_ENCODER;
        traits->rank = kHardwareCodecRank;
        traits->mediaType = encoderMediaType(codec);
        traits->owner = "default";

        auto reflector = mReflector;
        ComponentEntry entry;
        entry.traits = traits;
        entry.makeComponent = [reflector, codec](c2_node_id_t id) {
            auto intf = std::make_shared<V4l2EncoderIntf>(reflector, codec);
            return std::make_shared<V4l2Encoder>(intf, id);
        };
        entry.makeInterface = [reflector, codec](c2_node_id_t id) {
            auto intf = std::make_shared<V4l2EncoderIntf>(reflector, codec);
            return std::make_shared<V4l2ComponentInterface<V4l2EncoderIntf>>(
                    encoderComponentName(codec), id, intf);
        };
        ALOGI("Registered hardware encoder: %s (%s)", traits->name.c_str(),
              traits->mediaType.c_str());
        mEntries.emplace(traits->name, std::move(entry));
    }

    void registerSupportedCodecs() {
        auto decFmts = probeDeviceFormats(kDecoderDevicePath, V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE);
        auto hasDec = [&](uint32_t fourcc) {
            return std::find(decFmts.begin(), decFmts.end(), fourcc) != decFmts.end();
        };
        if (hasDec(V4L2_PIX_FMT_H264)) addDecoder(DecoderCodec::AVC);
        if (hasDec(V4L2_PIX_FMT_HEVC)) addDecoder(DecoderCodec::HEVC);
        if (hasDec(V4L2_PIX_FMT_VP9)) addDecoder(DecoderCodec::VP9);
        if (hasDec(V4L2_PIX_FMT_AV1)) addDecoder(DecoderCodec::AV1);

        auto encFmts = probeDeviceFormats(kEncoderDevicePath, V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE);
        auto hasEnc = [&](uint32_t fourcc) {
            return std::find(encFmts.begin(), encFmts.end(), fourcc) != encFmts.end();
        };
        if (hasEnc(V4L2_PIX_FMT_H264)) addEncoder(EncoderCodec::AVC);
        if (hasEnc(V4L2_PIX_FMT_HEVC)) addEncoder(EncoderCodec::HEVC);

        if (mEntries.empty()) {
            ALOGI("No host V4L2 M2M video codecs detected; falling back to software codecs");
        }
    }

    std::shared_ptr<C2ReflectorHelper> mReflector;
    StoreInterface mInterface;
    std::map<C2String, ComponentEntry> mEntries;
    std::atomic<c2_node_id_t> mNextNodeId{1};
};

}  // namespace

}  // namespace droidloom::v4l2c2

int main(int /*argc*/, char** /*argv*/) {
    signal(SIGPIPE, SIG_IGN);

    ABinderProcess_setThreadPoolMaxThreadCount(droidloom::v4l2c2::kBinderThreadCount);
    ABinderProcess_startThreadPool();

    using namespace ::aidl::android::hardware::media::c2;
    auto c2Store = std::make_shared<droidloom::v4l2c2::DroidloomV4l2Store>();
    std::shared_ptr<IComponentStore> store =
            ::ndk::SharedRefBase::make<utils::ComponentStore>(c2Store);
    if (!store) {
        ALOGE("Failed to create Codec2 AIDL ComponentStore");
        return 1;
    }

    const std::string serviceName = std::string(IComponentStore::descriptor) + "/default";
    binder_exception_t ex = AServiceManager_addService(
            store->asBinder().get(), serviceName.c_str());
    if (ex != EX_NONE) {
        ALOGE("Failed to register %s: %d", serviceName.c_str(), ex);
        return 1;
    }

    ALOGI("Registered %s", serviceName.c_str());
    ABinderProcess_joinThreadPool();
    return 0;
}
