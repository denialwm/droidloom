/*
 * Copyright 2026 Denial OS / Droidloom Contributors
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 */

#pragma once

#include <condition_variable>
#include <cstdint>
#include <cstring>
#include <deque>
#include <functional>
#include <list>
#include <map>
#include <memory>
#include <mutex>
#include <string>
#include <thread>
#include <type_traits>
#include <vector>

#include <C2Component.h>
#include <C2Config.h>
#include <C2PlatformSupport.h>
#include <util/C2InterfaceHelper.h>

namespace droidloom::c2 {

template <typename T, typename... Args>
std::shared_ptr<T> AllocSharedString(const Args(&... args), const char* str) {
    const size_t len = std::strlen(str) + 1;
    std::shared_ptr<T> ret = T::AllocShared(len, args...);
    std::memcpy(ret->m.value, str, len);
    return ret;
}

template <typename T, typename... Args>
std::shared_ptr<T> AllocSharedString(const Args(&... args), const std::string& str) {
    return AllocSharedString<T>(args..., str.c_str());
}

template <typename T>
struct Setter {
    using type = typename std::remove_reference<T>::type;

    static C2R NonStrictValueWithNoDeps(bool /*mayBlock*/, C2InterfaceHelper::C2P<type>& me) {
        return me.F(me.v.value).validatePossible(me.v.value);
    }

    static C2R NonStrictValuesWithNoDeps(bool /*mayBlock*/, C2InterfaceHelper::C2P<type>& me) {
        C2R res = C2R::Ok();
        for (size_t ix = 0; ix < me.v.flexCount(); ++ix) {
            res.plus(me.F(me.v.m.values[ix]).validatePossible(me.v.m.values[ix]));
        }
        return res;
    }

    static C2R StrictValueWithNoDeps(bool /*mayBlock*/,
                                     const C2InterfaceHelper::C2P<type>& old,
                                     C2InterfaceHelper::C2P<type>& me) {
        if (!me.F(me.v.value).supportsNow(me.v.value)) {
            me.set().value = old.v.value;
        }
        return me.F(me.v.value).validatePossible(me.v.value);
    }
};

class InterfaceBase : public C2InterfaceHelper {
public:
    InterfaceBase(const std::shared_ptr<C2ReflectorHelper>& reflector,
                      C2String name,
                      C2Component::kind_t kind,
                      C2String mediaType);
    ~InterfaceBase() override = default;

    C2BlockPool::local_id_t outputPoolId() const {
        if (mOutputPoolIds && mOutputPoolIds->flexCount() >= 1) {
            return mOutputPoolIds->m.values[0];
        }
        return mIsEncoder ? C2BlockPool::BASIC_LINEAR : C2BlockPool::BASIC_GRAPHIC;
    }

protected:
    void addZeroInputLatency();
    void addZeroOutputLatency();
    void addZeroPipelineLatency();
    void addZeroPrivateBuffers();
    void addZeroReferences();
    void addNoTimeStretch();

private:
    bool mIsEncoder = false;
    std::shared_ptr<C2ApiFeaturesSetting> mApiFeatures;
    std::shared_ptr<C2ComponentNameSetting> mName;
    std::shared_ptr<C2ComponentKindSetting> mKind;
    std::shared_ptr<C2ComponentDomainSetting> mDomain;
    std::shared_ptr<C2PortStreamCountTuning::input> mInputStreamCount;
    std::shared_ptr<C2PortStreamCountTuning::output> mOutputStreamCount;
    std::shared_ptr<C2StreamBufferTypeSetting::input> mInputFormat;
    std::shared_ptr<C2StreamBufferTypeSetting::output> mOutputFormat;
    std::shared_ptr<C2PortMediaTypeSetting::input> mInputMediaType;
    std::shared_ptr<C2PortMediaTypeSetting::output> mOutputMediaType;
    std::shared_ptr<C2PortAllocatorsTuning::input> mInputAllocators;
    std::shared_ptr<C2PortAllocatorsTuning::output> mOutputAllocators;
    std::shared_ptr<C2PortBlockPoolsTuning::output> mOutputPoolIds;
    std::shared_ptr<C2SubscribedParamIndicesTuning> mSubscribedParamIndices;

    std::shared_ptr<C2PortRequestedDelayTuning::input> mReqInputDelay;
    std::shared_ptr<C2PortActualDelayTuning::input> mActInputDelay;
    std::shared_ptr<C2PortRequestedDelayTuning::output> mReqOutputDelay;
    std::shared_ptr<C2PortActualDelayTuning::output> mActOutputDelay;
    std::shared_ptr<C2RequestedPipelineDelayTuning> mReqPipelineDelay;
    std::shared_ptr<C2ActualPipelineDelayTuning> mActPipelineDelay;
    std::shared_ptr<C2MaxPrivateBufferCountTuning> mMaxPrivateBufs;
    std::shared_ptr<C2PrivateAllocatorsTuning> mPrivateAllocators;
    std::shared_ptr<C2PrivateBlockPoolsTuning> mPrivateBlockPools;
    std::shared_ptr<C2StreamMaxReferenceAgeTuning::input> mInputMaxRefAge;
    std::shared_ptr<C2StreamMaxReferenceCountTuning::input> mInputMaxRefCount;
    std::shared_ptr<C2StreamMaxReferenceAgeTuning::output> mOutputMaxRefAge;
    std::shared_ptr<C2StreamMaxReferenceCountTuning::output> mOutputMaxRefCount;
    std::shared_ptr<C2ComponentTimeStretchTuning> mTimeStretch;
};

template <typename T>
class ComponentInterface : public C2ComponentInterface {
public:
    ComponentInterface(C2String name, c2_node_id_t id, const std::shared_ptr<T>& impl)
        : mName(std::move(name)), mId(id), mImpl(impl) {}

    C2String getName() const override { return mName; }
    c2_node_id_t getId() const override { return mId; }

    c2_status_t query_vb(const std::vector<C2Param*>& stackParams,
                         const std::vector<C2Param::Index>& heapParamIndices,
                         c2_blocking_t mayBlock,
                         std::vector<std::unique_ptr<C2Param>>* const heapParams) const override {
        return mImpl->query(stackParams, heapParamIndices, mayBlock, heapParams);
    }

    c2_status_t config_vb(const std::vector<C2Param*>& params,
                          c2_blocking_t mayBlock,
                          std::vector<std::unique_ptr<C2SettingResult>>* const failures) override {
        return mImpl->config(params, mayBlock, failures);
    }

    c2_status_t createTunnel_sm(c2_node_id_t) override { return C2_OMITTED; }
    c2_status_t releaseTunnel_sm(c2_node_id_t) override { return C2_OMITTED; }

    c2_status_t querySupportedParams_nb(
            std::vector<std::shared_ptr<C2ParamDescriptor>>* const params) const override {
        return mImpl->querySupportedParams(params);
    }

    c2_status_t querySupportedValues_vb(std::vector<C2FieldSupportedValuesQuery>& fields,
                                        c2_blocking_t mayBlock) const override {
        return mImpl->querySupportedValues(fields, mayBlock);
    }

private:
    C2String mName;
    c2_node_id_t mId;
    std::shared_ptr<T> mImpl;
};

// The Codec2 component shell every Droidloom hardware codec shares: state
// machine, work queue, pending work and one worker thread. A backend (V4L2
// M2M, Vulkan Video) implements the virtuals below; all of them run on the
// worker thread.
class Component : public C2Component, public std::enable_shared_from_this<Component> {
public:
    explicit Component(const std::shared_ptr<C2ComponentInterface>& intf);
    ~Component() override;

    c2_status_t setListener_vb(const std::shared_ptr<Listener>& listener,
                               c2_blocking_t mayBlock) override;
    c2_status_t queue_nb(std::list<std::unique_ptr<C2Work>>* const items) override;
    c2_status_t announce_nb(const std::vector<C2WorkOutline>& items) override;
    c2_status_t flush_sm(flush_mode_t mode,
                         std::list<std::unique_ptr<C2Work>>* const flushedWork) override;
    c2_status_t drain_nb(drain_mode_t mode) override;
    c2_status_t start() override;
    c2_status_t stop() override;
    c2_status_t reset() override;
    c2_status_t release() override;
    std::shared_ptr<C2ComponentInterface> intf() override { return mIntf; }

protected:
    virtual c2_status_t onInit() = 0;
    virtual c2_status_t onStop() = 0;
    virtual void onReset() = 0;
    virtual void onRelease() = 0;
    virtual c2_status_t onFlush() = 0;
    virtual void process(const std::unique_ptr<C2Work>& work,
                         const std::shared_ptr<C2BlockPool>& pool) = 0;
    virtual c2_status_t drain(drain_mode_t mode,
                              const std::shared_ptr<C2BlockPool>& pool) = 0;
    virtual int hardwarePollFd() const { return -1; }
    virtual void onPollReady(const std::shared_ptr<C2BlockPool>& /*pool*/) {}

    // Must be called from the worker thread (inside process() or drain()).
    bool finishPending(uint64_t frameIndex,
                       const std::function<void(const std::unique_ptr<C2Work>&)>& fillWork);
    bool hasPendingWork() const;
    void dropAllPendingWork();

    static std::shared_ptr<C2Buffer> createLinearBuffer(
            const std::shared_ptr<C2LinearBlock>& block, size_t offset, size_t size);
    static std::shared_ptr<C2Buffer> createGraphicBuffer(
            const std::shared_ptr<C2GraphicBlock>& block, const C2Rect& crop);

private:
    enum class State {
        UNINITIALIZED,
        STOPPED,
        RUNNING,
        RELEASED,
    };

    struct QueueEntry {
        std::unique_ptr<C2Work> work;
        bool isDrain = false;
        drain_mode_t drainMode = DRAIN_COMPONENT_WITH_EOS;
    };

    void workerLoop();
    void wakeWorker();
    bool ensureBlockPoolLocked(std::shared_ptr<C2BlockPool>* outPool);
    void deliverWork(std::unique_ptr<C2Work> work);
    void deliverError(c2_status_t err);

    std::shared_ptr<C2ComponentInterface> mIntf;
    std::shared_ptr<C2BlockPool> mOutputBlockPool;
    int mWakeFd = -1;

    mutable std::mutex mMutex;
    std::condition_variable mCv;
    std::condition_variable mCmdCv;

    State mState = State::UNINITIALIZED;
    std::shared_ptr<Listener> mListener;
    std::deque<QueueEntry> mWorkQueue;
    std::map<uint64_t, std::unique_ptr<C2Work>> mPendingWork;
    uint64_t mGeneration = 0;
    bool mFlushPending = false;
    bool mStopWorker = false;
    bool mCmdPending = false;
    std::function<void()> mCmdFunc;
    std::thread mWorker;
};

}  // namespace droidloom::c2
