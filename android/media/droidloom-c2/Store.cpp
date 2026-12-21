/*
 * Copyright 2026 Denial OS / Droidloom Contributors
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 */

#define LOG_TAG "android.hardware.media.c2-service.droidloom"

#include "Store.h"

#include <signal.h>

#include <cstring>

#include <android/binder_manager.h>
#include <android/binder_process.h>
#include <codec2/aidl/ComponentStore.h>
#include <log/log.h>

namespace droidloom::c2 {

namespace {

constexpr int kBinderThreadCount = 8;
constexpr C2Component::rank_t kHardwareCodecRank = 0x100;

}  // namespace

Store::StoreInterface::StoreInterface(const std::shared_ptr<C2ReflectorHelper>& helper)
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

C2R Store::StoreInterface::SetIonUsage(bool /*mayBlock*/, C2P<C2StoreIonUsageInfo>& me) {
    me.set().heapMask = ~0u;
    me.set().allocFlags = 0;
    me.set().minAlignment = 0;
    return C2R::Ok();
}

C2R Store::StoreInterface::SetDmaBufUsage(bool /*mayBlock*/,
                                          C2P<C2StoreDmaBufUsageInfo>& me) {
    std::strncpy(me.set().m.heapName, "system", me.v.flexCount());
    me.set().m.allocFlags = 0;
    return C2R::Ok();
}

Store::Store()
    : mReflector(std::make_shared<C2ReflectorHelper>()),
      mInterface(mReflector) {}

std::shared_ptr<const C2Component::Traits> Store::makeTraits(C2Component::kind_t kind,
                                                             const std::string& name,
                                                             const std::string& mediaType) {
    auto traits = std::make_shared<C2Component::Traits>();
    traits->name = name;
    traits->domain = C2Component::DOMAIN_VIDEO;
    traits->kind = kind;
    traits->rank = kHardwareCodecRank;
    traits->mediaType = mediaType;
    traits->owner = "default";
    return traits;
}

void Store::insert(Entry entry) {
    ALOGI("Registered hardware %s: %s (%s)",
          entry.traits->kind == C2Component::KIND_ENCODER ? "encoder" : "decoder",
          entry.traits->name.c_str(), entry.traits->mediaType.c_str());
    C2String name = entry.traits->name;
    mEntries.emplace(std::move(name), std::move(entry));
}

c2_status_t Store::createComponent(C2String name,
                                   std::shared_ptr<C2Component>* const component) {
    auto it = mEntries.find(name);
    if (it == mEntries.end()) {
        return C2_NOT_FOUND;
    }
    *component = it->second.makeComponent(mNextNodeId.fetch_add(1));
    return *component ? C2_OK : C2_NO_MEMORY;
}

c2_status_t Store::createInterface(C2String name,
                                   std::shared_ptr<C2ComponentInterface>* const interface) {
    auto it = mEntries.find(name);
    if (it == mEntries.end()) {
        return C2_NOT_FOUND;
    }
    *interface = it->second.makeInterface(mNextNodeId.fetch_add(1));
    return *interface ? C2_OK : C2_NO_MEMORY;
}

std::vector<std::shared_ptr<const C2Component::Traits>> Store::listComponents() {
    std::vector<std::shared_ptr<const C2Component::Traits>> list;
    list.reserve(mEntries.size());
    for (const auto& kv : mEntries) {
        list.push_back(kv.second.traits);
    }
    return list;
}

c2_status_t Store::copyBuffer(std::shared_ptr<C2GraphicBuffer> /*src*/,
                              std::shared_ptr<C2GraphicBuffer> /*dst*/) {
    return C2_OMITTED;
}

c2_status_t Store::query_sm(const std::vector<C2Param*>& stackParams,
                            const std::vector<C2Param::Index>& heapParamIndices,
                            std::vector<std::unique_ptr<C2Param>>* const heapParams) const {
    return mInterface.query(stackParams, heapParamIndices, C2_MAY_BLOCK, heapParams);
}

c2_status_t Store::config_sm(const std::vector<C2Param*>& params,
                             std::vector<std::unique_ptr<C2SettingResult>>* const failures) {
    return mInterface.config(params, C2_MAY_BLOCK, failures);
}

c2_status_t Store::querySupportedParams_nb(
        std::vector<std::shared_ptr<C2ParamDescriptor>>* const params) const {
    return mInterface.querySupportedParams(params);
}

c2_status_t Store::querySupportedValues_sm(
        std::vector<C2FieldSupportedValuesQuery>& fields) const {
    return mInterface.querySupportedValues(fields, C2_MAY_BLOCK);
}

int runStoreService(const std::shared_ptr<C2ComponentStore>& c2Store) {
    signal(SIGPIPE, SIG_IGN);

    ABinderProcess_setThreadPoolMaxThreadCount(kBinderThreadCount);
    ABinderProcess_startThreadPool();

    using namespace ::aidl::android::hardware::media::c2;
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

}  // namespace droidloom::c2
