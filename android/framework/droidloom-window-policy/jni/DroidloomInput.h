// Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later
#pragma once
#include <binder/IBinder.h>
#include <binder/Parcel.h>
#include <jni.h>
#include <atomic>
#include <memory>
#include <mutex>
namespace android {
class EventHub;
class InputManager;
class InputReaderInterface;
namespace inputdispatcher { class InputDispatcher; }
class DroidloomInput {
public:
    // Keep InputManager's allocation/layout compatible with prebuilt JNI users.
    static void registerManager(InputManager*, inputdispatcher::InputDispatcher&,
            InputReaderInterface&, std::shared_ptr<EventHub>, JavaVM*);
    static std::shared_ptr<DroidloomInput> forManager(InputManager*);
    static void unregisterManager(InputManager*);
    DroidloomInput(inputdispatcher::InputDispatcher& dispatcher, InputReaderInterface& reader,
            std::shared_ptr<EventHub> eventHub, JavaVM* vm);
    ~DroidloomInput();
    status_t transact(uint32_t code, const Parcel& data, Parcel* reply);
    void stop();
private:
    static bool inject(uintptr_t context, const struct DroidloomInputEvent* event, uintptr_t token);
    static bool workerLifecycle(uintptr_t context, bool starting);
    static bool controller(uintptr_t context, uint32_t operation, uint32_t id, int32_t fd,
            uintptr_t token);
    int32_t hostDevice(const char* uniqueId, std::atomic<int32_t>& known);
    inputdispatcher::InputDispatcher& mDispatcher;
    InputReaderInterface& mReader;
    const std::shared_ptr<EventHub> mEventHub;
    JavaVM* const mVm;
    std::mutex mRegistrationLock;
    std::mutex mPowerLock;
    sp<IBinder> mPower;
    std::atomic<int32_t> mStylusDevice{-1};
    std::atomic<int32_t> mTouchscreenDevice{-1};
    void* mNative;
};
} // namespace android
