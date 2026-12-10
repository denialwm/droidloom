/*
 * Copyright 2026 Denial OS / Droidloom Contributors
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 */

#define LOG_TAG "DroidloomV4l2C2"

#include "V4l2Component.h"

#include <poll.h>
#include <sys/eventfd.h>
#include <unistd.h>

#include <media/stagefright/foundation/MediaDefs.h>
#include <log/log.h>

namespace droidloom::v4l2c2 {

namespace {

C2R SubscribedParamIndicesSetter(
        bool /*mayBlock*/,
        C2InterfaceHelper::C2P<C2SubscribedParamIndicesTuning>& /*me*/) {
    return C2R::Ok();
}

}  // namespace

V4l2InterfaceBase::V4l2InterfaceBase(const std::shared_ptr<C2ReflectorHelper>& reflector,
                                     C2String name,
                                     C2Component::kind_t kind,
                                     C2String mediaType)
    : C2InterfaceHelper(reflector), mIsEncoder(kind == C2Component::KIND_ENCODER) {
    setDerivedInstance(this);

    addParameter(
            DefineParam(mApiFeatures, C2_PARAMKEY_API_FEATURES)
            .withConstValue(new C2ApiFeaturesSetting(C2Config::api_feature_t(
                    API_REFLECTION |
                    API_VALUES |
                    API_CURRENT_VALUES |
                    API_DEPENDENCY |
                    API_SAME_INPUT_BUFFER)))
            .build());

    addParameter(
            DefineParam(mName, C2_PARAMKEY_COMPONENT_NAME)
            .withConstValue(AllocSharedString<C2ComponentNameSetting>(name.c_str()))
            .build());

    addParameter(
            DefineParam(mKind, C2_PARAMKEY_COMPONENT_KIND)
            .withConstValue(new C2ComponentKindSetting(kind))
            .build());

    addParameter(
            DefineParam(mDomain, C2_PARAMKEY_COMPONENT_DOMAIN)
            .withConstValue(new C2ComponentDomainSetting(C2Component::DOMAIN_VIDEO))
            .build());

    addParameter(
            DefineParam(mInputStreamCount, C2_PARAMKEY_INPUT_STREAM_COUNT)
            .withConstValue(new C2PortStreamCountTuning::input(1))
            .build());

    addParameter(
            DefineParam(mOutputStreamCount, C2_PARAMKEY_OUTPUT_STREAM_COUNT)
            .withConstValue(new C2PortStreamCountTuning::output(1))
            .build());

    const int poolMask = android::GetCodec2PoolMask();
    const C2Allocator::id_t linearAlloc = android::GetPreferredLinearAllocatorId(poolMask);
    const C2Allocator::id_t graphicAlloc = android::C2PlatformAllocatorStore::GRALLOC;

    addParameter(
            DefineParam(mInputFormat, C2_PARAMKEY_INPUT_STREAM_BUFFER_TYPE)
            .withConstValue(new C2StreamBufferTypeSetting::input(
                    0u, mIsEncoder ? C2BufferData::GRAPHIC : C2BufferData::LINEAR))
            .build());

    addParameter(
            DefineParam(mInputMediaType, C2_PARAMKEY_INPUT_MEDIA_TYPE)
            .withConstValue(AllocSharedString<C2PortMediaTypeSetting::input>(
                    mIsEncoder ? android::MEDIA_MIMETYPE_VIDEO_RAW : mediaType.c_str()))
            .build());

    addParameter(
            DefineParam(mOutputFormat, C2_PARAMKEY_OUTPUT_STREAM_BUFFER_TYPE)
            .withConstValue(new C2StreamBufferTypeSetting::output(
                    0u, mIsEncoder ? C2BufferData::LINEAR : C2BufferData::GRAPHIC))
            .build());

    addParameter(
            DefineParam(mOutputMediaType, C2_PARAMKEY_OUTPUT_MEDIA_TYPE)
            .withConstValue(AllocSharedString<C2PortMediaTypeSetting::output>(
                    mIsEncoder ? mediaType.c_str() : android::MEDIA_MIMETYPE_VIDEO_RAW))
            .build());

    C2Allocator::id_t inAllocs[1] = { mIsEncoder ? graphicAlloc : linearAlloc };
    C2Allocator::id_t outAllocs[1] = { mIsEncoder ? linearAlloc : graphicAlloc };
    C2BlockPool::local_id_t outPools[1] = {
        mIsEncoder ? C2BlockPool::BASIC_LINEAR : C2BlockPool::BASIC_GRAPHIC
    };

    addParameter(
            DefineParam(mInputAllocators, C2_PARAMKEY_INPUT_ALLOCATORS)
            .withDefault(C2PortAllocatorsTuning::input::AllocShared(inAllocs))
            .withFields({ C2F(mInputAllocators, m.values[0]).any(),
                          C2F(mInputAllocators, m.values).inRange(0, 1) })
            .withSetter(Setter<C2PortAllocatorsTuning::input>::NonStrictValuesWithNoDeps)
            .build());

    addParameter(
            DefineParam(mOutputAllocators, C2_PARAMKEY_OUTPUT_ALLOCATORS)
            .withDefault(C2PortAllocatorsTuning::output::AllocShared(outAllocs))
            .withFields({ C2F(mOutputAllocators, m.values[0]).any(),
                          C2F(mOutputAllocators, m.values).inRange(0, 1) })
            .withSetter(Setter<C2PortAllocatorsTuning::output>::NonStrictValuesWithNoDeps)
            .build());

    addParameter(
            DefineParam(mOutputPoolIds, C2_PARAMKEY_OUTPUT_BLOCK_POOLS)
            .withDefault(C2PortBlockPoolsTuning::output::AllocShared(outPools))
            .withFields({ C2F(mOutputPoolIds, m.values[0]).any(),
                          C2F(mOutputPoolIds, m.values).inRange(0, 1) })
            .withSetter(Setter<C2PortBlockPoolsTuning::output>::NonStrictValuesWithNoDeps)
            .build());

    addParameter(
            DefineParam(mSubscribedParamIndices, C2_PARAMKEY_SUBSCRIBED_PARAM_INDICES)
            .withDefault(C2SubscribedParamIndicesTuning::AllocShared(0u))
            .withFields({ C2F(mSubscribedParamIndices, m.values[0]).any(),
                          C2F(mSubscribedParamIndices, m.values).any() })
            .withSetter(SubscribedParamIndicesSetter)
            .build());
}

void V4l2InterfaceBase::addZeroInputLatency() {
    addParameter(
            DefineParam(mReqInputDelay, C2_PARAMKEY_INPUT_DELAY_REQUEST)
            .withConstValue(new C2PortRequestedDelayTuning::input(0u))
            .build());
    addParameter(
            DefineParam(mActInputDelay, C2_PARAMKEY_INPUT_DELAY)
            .withConstValue(new C2PortActualDelayTuning::input(0u))
            .build());
}

void V4l2InterfaceBase::addZeroOutputLatency() {
    addParameter(
            DefineParam(mReqOutputDelay, C2_PARAMKEY_OUTPUT_DELAY_REQUEST)
            .withConstValue(new C2PortRequestedDelayTuning::output(0u))
            .build());
    addParameter(
            DefineParam(mActOutputDelay, C2_PARAMKEY_OUTPUT_DELAY)
            .withConstValue(new C2PortActualDelayTuning::output(0u))
            .build());
}

void V4l2InterfaceBase::addZeroPipelineLatency() {
    addParameter(
            DefineParam(mReqPipelineDelay, C2_PARAMKEY_PIPELINE_DELAY_REQUEST)
            .withConstValue(new C2RequestedPipelineDelayTuning(0u))
            .build());
    addParameter(
            DefineParam(mActPipelineDelay, C2_PARAMKEY_PIPELINE_DELAY)
            .withConstValue(new C2ActualPipelineDelayTuning(0u))
            .build());
}

void V4l2InterfaceBase::addZeroPrivateBuffers() {
    addParameter(
            DefineParam(mMaxPrivateBufs, C2_PARAMKEY_MAX_PRIVATE_BUFFER_COUNT)
            .withConstValue(C2MaxPrivateBufferCountTuning::AllocShared(0u))
            .build());
    addParameter(
            DefineParam(mPrivateAllocators, C2_PARAMKEY_PRIVATE_ALLOCATORS)
            .withConstValue(C2PrivateAllocatorsTuning::AllocShared(0u))
            .build());
    addParameter(
            DefineParam(mPrivateBlockPools, C2_PARAMKEY_PRIVATE_BLOCK_POOLS)
            .withConstValue(C2PrivateBlockPoolsTuning::AllocShared(0u))
            .build());
}

void V4l2InterfaceBase::addZeroReferences() {
    addParameter(
            DefineParam(mInputMaxRefAge, C2_PARAMKEY_INPUT_MAX_REFERENCE_AGE)
            .withConstValue(new C2StreamMaxReferenceAgeTuning::input(0u, 0u))
            .build());
    addParameter(
            DefineParam(mInputMaxRefCount, C2_PARAMKEY_INPUT_MAX_REFERENCE_COUNT)
            .withConstValue(new C2StreamMaxReferenceCountTuning::input(0u, 0u))
            .build());
    addParameter(
            DefineParam(mOutputMaxRefAge, C2_PARAMKEY_OUTPUT_MAX_REFERENCE_AGE)
            .withConstValue(new C2StreamMaxReferenceAgeTuning::output(0u, 0u))
            .build());
    addParameter(
            DefineParam(mOutputMaxRefCount, C2_PARAMKEY_OUTPUT_MAX_REFERENCE_COUNT)
            .withConstValue(new C2StreamMaxReferenceCountTuning::output(0u, 0u))
            .build());
}

void V4l2InterfaceBase::addNoTimeStretch() {
    addParameter(
            DefineParam(mTimeStretch, C2_PARAMKEY_TIME_STRETCH)
            .withConstValue(new C2ComponentTimeStretchTuning(1.0f))
            .build());
}

////////////////////////////////////////////////////////////////////////////////

V4l2Component::V4l2Component(const std::shared_ptr<C2ComponentInterface>& intf)
    : mIntf(intf),
      mWakeFd(::eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC)),
      mWorker(&V4l2Component::workerLoop, this) {}

V4l2Component::~V4l2Component() {
    {
        std::lock_guard<std::mutex> lock(mMutex);
        mStopWorker = true;
    }
    wakeWorker();
    if (mWorker.joinable()) {
        mWorker.join();
    }
    if (mWakeFd >= 0) {
        ::close(mWakeFd);
        mWakeFd = -1;
    }
}

void V4l2Component::wakeWorker() {
    mCv.notify_all();
    if (mWakeFd >= 0) {
        uint64_t one = 1;
        ssize_t ignored = ::write(mWakeFd, &one, sizeof(one));
        (void)ignored;
    }
}

c2_status_t V4l2Component::setListener_vb(const std::shared_ptr<Listener>& listener,
                                          c2_blocking_t mayBlock) {
    (void)mayBlock;
    std::lock_guard<std::mutex> lock(mMutex);
    if (mState == State::RUNNING && listener) {
        return C2_BAD_STATE;
    }
    mListener = listener;
    return C2_OK;
}

c2_status_t V4l2Component::queue_nb(std::list<std::unique_ptr<C2Work>>* const items) {
    std::lock_guard<std::mutex> lock(mMutex);
    if (mState != State::RUNNING) {
        return C2_BAD_STATE;
    }
    while (!items->empty()) {
        QueueEntry entry;
        entry.work = std::move(items->front());
        items->pop_front();
        mWorkQueue.push_back(std::move(entry));
    }
    wakeWorker();
    return C2_OK;
}

c2_status_t V4l2Component::announce_nb(const std::vector<C2WorkOutline>& /*items*/) {
    return C2_OMITTED;
}

c2_status_t V4l2Component::flush_sm(flush_mode_t /*mode*/,
                                    std::list<std::unique_ptr<C2Work>>* const flushedWork) {
    std::unique_lock<std::mutex> lock(mMutex);
    if (mState != State::RUNNING) {
        return C2_BAD_STATE;
    }
    ++mGeneration;
    mFlushPending = true;
    while (!mWorkQueue.empty()) {
        if (mWorkQueue.front().work) {
            flushedWork->push_back(std::move(mWorkQueue.front().work));
        }
        mWorkQueue.pop_front();
    }
    for (auto& kv : mPendingWork) {
        if (kv.second) {
            flushedWork->push_back(std::move(kv.second));
        }
    }
    mPendingWork.clear();

    // Synchronously flush V4L2 queues on the worker thread so no stale buffers remain.
    c2_status_t err = C2_OK;
    mCmdFunc = [this, &err]() {
        err = onFlush();
    };
    mCmdPending = true;
    wakeWorker();
    mCmdCv.wait(lock, [this]() { return !mCmdPending || mStopWorker; });
    mFlushPending = false;
    return err;
}

c2_status_t V4l2Component::drain_nb(drain_mode_t mode) {
    if (mode == DRAIN_CHAIN) {
        return C2_OMITTED;
    }
    std::lock_guard<std::mutex> lock(mMutex);
    if (mState != State::RUNNING) {
        return C2_BAD_STATE;
    }
    QueueEntry entry;
    entry.isDrain = true;
    entry.drainMode = mode;
    mWorkQueue.push_back(std::move(entry));
    wakeWorker();
    return C2_OK;
}

c2_status_t V4l2Component::start() {
    std::unique_lock<std::mutex> lock(mMutex);
    if (mState == State::RUNNING || mState == State::RELEASED) {
        return C2_BAD_STATE;
    }
    const bool needsInit = (mState == State::UNINITIALIZED);
    c2_status_t err = C2_OK;
    if (needsInit) {
        mCmdFunc = [this, &err]() { err = onInit(); };
        mCmdPending = true;
        wakeWorker();
        mCmdCv.wait(lock, [this]() { return !mCmdPending || mStopWorker; });
        if (err != C2_OK) {
            return err;
        }
    }
    mState = State::RUNNING;
    wakeWorker();
    return C2_OK;
}

c2_status_t V4l2Component::stop() {
    std::unique_lock<std::mutex> lock(mMutex);
    if (mState != State::RUNNING) {
        return C2_BAD_STATE;
    }
    mState = State::STOPPED;
    ++mGeneration;
    mWorkQueue.clear();
    mPendingWork.clear();
    c2_status_t err = C2_OK;
    mCmdFunc = [this, &err]() {
        err = onStop();
        mOutputBlockPool.reset();
    };
    mCmdPending = true;
    wakeWorker();
    mCmdCv.wait(lock, [this]() { return !mCmdPending || mStopWorker; });
    return err;
}

c2_status_t V4l2Component::reset() {
    std::unique_lock<std::mutex> lock(mMutex);
    if (mState == State::RELEASED) {
        return C2_BAD_STATE;
    }
    mState = State::UNINITIALIZED;
    ++mGeneration;
    mWorkQueue.clear();
    mPendingWork.clear();
    mCmdFunc = [this]() {
        onReset();
        mOutputBlockPool.reset();
    };
    mCmdPending = true;
    wakeWorker();
    mCmdCv.wait(lock, [this]() { return !mCmdPending || mStopWorker; });
    return C2_OK;
}

c2_status_t V4l2Component::release() {
    std::unique_lock<std::mutex> lock(mMutex);
    if (mState == State::RELEASED) {
        return C2_OK;
    }
    mState = State::RELEASED;
    ++mGeneration;
    mWorkQueue.clear();
    mPendingWork.clear();
    mCmdFunc = [this]() {
        onRelease();
        mOutputBlockPool.reset();
    };
    mCmdPending = true;
    wakeWorker();
    mCmdCv.wait(lock, [this]() { return !mCmdPending || mStopWorker; });
    return C2_OK;
}

bool V4l2Component::ensureBlockPoolLocked(std::shared_ptr<C2BlockPool>* outPool) {
    if (mOutputBlockPool) {
        *outPool = mOutputBlockPool;
        return true;
    }
    C2StreamBufferTypeSetting::output outputFormat(0u);
    std::vector<std::unique_ptr<C2Param>> params;
    c2_status_t err = mIntf->query_vb(
            { &outputFormat },
            { C2PortBlockPoolsTuning::output::PARAM_TYPE },
            C2_DONT_BLOCK,
            &params);
    if (err != C2_OK && err != C2_BAD_INDEX) {
        ALOGE("Failed to query output block pool: %d", err);
        return false;
    }
    C2BlockPool::local_id_t poolId =
            (outputFormat.value == C2BufferData::GRAPHIC)
                    ? C2BlockPool::BASIC_GRAPHIC
                    : C2BlockPool::BASIC_LINEAR;
    if (!params.empty()) {
        C2PortBlockPoolsTuning::output* pools =
                C2PortBlockPoolsTuning::output::From(params[0].get());
        if (pools && pools->flexCount() >= 1) {
            poolId = pools->m.values[0];
        }
    }
    std::shared_ptr<C2BlockPool> pool;
    err = android::GetCodec2BlockPool(poolId, shared_from_this(), &pool);
    if (err != C2_OK || !pool) {
        ALOGE("GetCodec2BlockPool(%llu) failed: %d",
              static_cast<unsigned long long>(poolId), err);
        return false;
    }
    mOutputBlockPool = pool;
    *outPool = pool;
    return true;
}

void V4l2Component::deliverWork(std::unique_ptr<C2Work> work) {
    std::shared_ptr<Listener> listener;
    {
        std::lock_guard<std::mutex> lock(mMutex);
        listener = mListener;
    }
    if (listener && work) {
        std::list<std::unique_ptr<C2Work>> list;
        list.push_back(std::move(work));
        listener->onWorkDone_nb(shared_from_this(), std::move(list));
    }
}

void V4l2Component::deliverError(c2_status_t err) {
    std::shared_ptr<Listener> listener;
    {
        std::lock_guard<std::mutex> lock(mMutex);
        listener = mListener;
    }
    if (listener) {
        listener->onError_nb(shared_from_this(), err);
    }
}

bool V4l2Component::finishPending(
        uint64_t frameIndex,
        const std::function<void(const std::unique_ptr<C2Work>&)>& fillWork) {
    std::unique_ptr<C2Work> work;
    {
        std::lock_guard<std::mutex> lock(mMutex);
        auto it = mPendingWork.find(frameIndex);
        if (it == mPendingWork.end()) {
            return false;
        }
        work = std::move(it->second);
        mPendingWork.erase(it);
    }
    if (work) {
        fillWork(work);
        deliverWork(std::move(work));
        return true;
    }
    return false;
}

bool V4l2Component::hasPendingWork() const {
    std::lock_guard<std::mutex> lock(mMutex);
    return !mPendingWork.empty();
}

void V4l2Component::dropAllPendingWork() {
    std::lock_guard<std::mutex> lock(mMutex);
    mPendingWork.clear();
}

std::shared_ptr<C2Buffer> V4l2Component::createLinearBuffer(
        const std::shared_ptr<C2LinearBlock>& block, size_t offset, size_t size) {
    return C2Buffer::CreateLinearBuffer(block->share(offset, size, C2Fence()));
}

std::shared_ptr<C2Buffer> V4l2Component::createGraphicBuffer(
        const std::shared_ptr<C2GraphicBlock>& block, const C2Rect& crop) {
    return C2Buffer::CreateGraphicBuffer(block->share(crop, C2Fence()));
}

void V4l2Component::workerLoop() {
    while (true) {
        QueueEntry entry;
        uint64_t gen = 0;
        bool hasEntry = false;
        bool shouldPollHw = false;
        std::function<void()> cmd;

        {
            std::unique_lock<std::mutex> lock(mMutex);
            if (!mStopWorker && !mCmdPending && mState == State::RUNNING &&
                mWorkQueue.empty() && !mPendingWork.empty() && hardwarePollFd() >= 0) {
                shouldPollHw = true;
            } else {
                mCv.wait(lock, [this]() {
                    return mStopWorker || mCmdPending ||
                           (mState == State::RUNNING &&
                            (!mWorkQueue.empty() ||
                             (!mPendingWork.empty() && hardwarePollFd() >= 0)));
                });
                if (mStopWorker && !mCmdPending) {
                    break;
                }
                if (mCmdPending) {
                    cmd = std::move(mCmdFunc);
                } else if (mState == State::RUNNING && !mWorkQueue.empty()) {
                    entry = std::move(mWorkQueue.front());
                    mWorkQueue.pop_front();
                    gen = mGeneration;
                    hasEntry = true;
                } else if (mState == State::RUNNING && !mPendingWork.empty() &&
                           hardwarePollFd() >= 0) {
                    shouldPollHw = true;
                }
            }
        }

        if (shouldPollHw) {
            int hwFd = hardwarePollFd();
            if (hwFd >= 0) {
                struct pollfd pfds[2] = {};
                nfds_t nfds = 1;
                pfds[0].fd = hwFd;
                pfds[0].events = POLLIN | POLLPRI;
                if (mWakeFd >= 0) {
                    pfds[1].fd = mWakeFd;
                    pfds[1].events = POLLIN;
                    nfds = 2;
                }
                int rc = ::poll(pfds, nfds, 25);
                if (nfds == 2 && (pfds[1].revents & POLLIN)) {
                    uint64_t drained = 0;
                    ssize_t ignored = ::read(mWakeFd, &drained, sizeof(drained));
                    (void)ignored;
                }
                if (rc > 0 && (pfds[0].revents & (POLLIN | POLLPRI))) {
                    std::shared_ptr<C2BlockPool> pool;
                    if (ensureBlockPoolLocked(&pool)) {
                        onPollReady(pool);
                    }
                }
            }
            continue;
        }

        if (cmd) {
            cmd();
            {
                std::lock_guard<std::mutex> lock(mMutex);
                mCmdPending = false;
            }
            mCmdCv.notify_all();
            continue;
        }

        if (!hasEntry) {
            continue;
        }

        std::shared_ptr<C2BlockPool> pool;
        if (!ensureBlockPoolLocked(&pool)) {
            deliverError(C2_NO_MEMORY);
            continue;
        }

        if (entry.isDrain) {
            c2_status_t err = drain(entry.drainMode, pool);
            if (err != C2_OK) {
                deliverError(err);
            }
            continue;
        }

        std::unique_ptr<C2Work> work = std::move(entry.work);
        if (!work) {
            continue;
        }

        // Apply any per-frame config updates before processing.
        if (!work->input.configUpdate.empty()) {
            std::vector<C2Param*> updates;
            updates.reserve(work->input.configUpdate.size());
            for (const auto& p : work->input.configUpdate) {
                if (p) {
                    updates.push_back(p.get());
                }
            }
            if (!updates.empty()) {
                std::vector<std::unique_ptr<C2SettingResult>> failures;
                mIntf->config_vb(updates, C2_MAY_BLOCK, &failures);
            }
        }

        if (!work->input.buffers.empty() && !work->input.buffers[0]) {
            work->input.buffers.clear();
        }

        process(work, pool);

        std::unique_ptr<C2Work> toDeliver;
        std::unique_ptr<C2Work> unexpected;
        {
            std::lock_guard<std::mutex> lock(mMutex);
            if (mGeneration != gen) {
                work->result = C2_NOT_FOUND;
                toDeliver = std::move(work);
            } else if (work->workletsProcessed != 0u) {
                toDeliver = std::move(work);
            } else {
                work->input.buffers.clear();
                uint64_t frameIndex = work->input.ordinal.frameIndex.peeku();
                auto it = mPendingWork.find(frameIndex);
                if (it != mPendingWork.end()) {
                    unexpected = std::move(it->second);
                    mPendingWork.erase(it);
                }
                mPendingWork.emplace(frameIndex, std::move(work));
            }
        }
        if (toDeliver) {
            deliverWork(std::move(toDeliver));
        }
        if (unexpected) {
            unexpected->result = C2_CORRUPTED;
            deliverWork(std::move(unexpected));
        }
    }
}

}  // namespace droidloom::v4l2c2
