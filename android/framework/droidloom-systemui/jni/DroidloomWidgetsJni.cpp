/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
#include <android/log.h>
#include <dlfcn.h>
#include <errno.h>
#include <jni.h>
#include <stdint.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

#include <mutex>

#define LOG_TAG "DroidloomWidgetsJni"

namespace {

using RegisterFn = int (*)(const char*, int);
using UnregisterFn = void (*)(const char*);

std::once_flag gResolveOnce;
RegisterFn gRegisterFn = nullptr;
UnregisterFn gUnregisterFn = nullptr;

void resolveLibguiSymbols() {
    gRegisterFn = reinterpret_cast<RegisterFn>(
            dlsym(RTLD_DEFAULT, "droidloom_register_widget_lane_factory"));
    gUnregisterFn = reinterpret_cast<UnregisterFn>(
            dlsym(RTLD_DEFAULT, "droidloom_unregister_widget_lane_factory"));
    if (gRegisterFn != nullptr && gUnregisterFn != nullptr) {
        return;
    }
    void* handle = dlopen("libgui.so", RTLD_NOLOAD | RTLD_LAZY);
    if (handle == nullptr) {
        handle = dlopen("libgui.so", RTLD_LAZY | RTLD_LOCAL);
    }
    if (handle == nullptr) {
        __android_log_print(ANDROID_LOG_WARN, LOG_TAG,
                            "libgui.so unavailable for widget frame lanes: %s", dlerror());
        return;
    }
    if (gRegisterFn == nullptr) {
        gRegisterFn = reinterpret_cast<RegisterFn>(
                dlsym(handle, "droidloom_register_widget_lane_factory"));
    }
    if (gUnregisterFn == nullptr) {
        gUnregisterFn = reinterpret_cast<UnregisterFn>(
                dlsym(handle, "droidloom_unregister_widget_lane_factory"));
    }
    if (gRegisterFn == nullptr || gUnregisterFn == nullptr) {
        __android_log_print(ANDROID_LOG_WARN, LOG_TAG,
                            "libgui.so missing Droidloom widget lane symbols");
    }
}

void ensureSymbols() {
    std::call_once(gResolveOnce, resolveLibguiSymbols);
}

} // namespace

extern "C" JNIEXPORT jint JNICALL
Java_com_android_systemui_widgets_WidgetsNative_nativeRegisterWidgetLaneFactory(
        JNIEnv* env, jclass, jstring jToken, jint factoryFd) {
    ensureSymbols();
    if (gRegisterFn == nullptr || jToken == nullptr || factoryFd < 0) {
        return -1;
    }
    const char* token = env->GetStringUTFChars(jToken, nullptr);
    if (token == nullptr) {
        return -1;
    }
    int rc = gRegisterFn(token, static_cast<int>(factoryFd));
    env->ReleaseStringUTFChars(jToken, token);
    return static_cast<jint>(rc);
}

extern "C" JNIEXPORT void JNICALL
Java_com_android_systemui_widgets_WidgetsNative_nativeUnregisterWidgetLaneFactory(
        JNIEnv* env, jclass, jstring jToken) {
    ensureSymbols();
    if (gUnregisterFn == nullptr || jToken == nullptr) {
        return;
    }
    const char* token = env->GetStringUTFChars(jToken, nullptr);
    if (token == nullptr) {
        return;
    }
    gUnregisterFn(token);
    env->ReleaseStringUTFChars(jToken, token);
}

extern "C" JNIEXPORT jint JNICALL
Java_com_android_systemui_widgets_WidgetsNative_nativeRecvPacket(
        JNIEnv* env, jclass, jint socketFd, jbyteArray jBuf, jintArray jOutFd) {
    if (socketFd < 0 || jBuf == nullptr) {
        return -EINVAL;
    }
    jsize cap = env->GetArrayLength(jBuf);
    if (cap <= 0) {
        return -EINVAL;
    }
    jint outFdValue = -1;
    if (jOutFd != nullptr && env->GetArrayLength(jOutFd) > 0) {
        env->SetIntArrayRegion(jOutFd, 0, 1, &outFdValue);
    }

    jbyte* buf = env->GetByteArrayElements(jBuf, nullptr);
    if (buf == nullptr) {
        return -ENOMEM;
    }

    iovec iov{};
    iov.iov_base = buf;
    iov.iov_len = static_cast<size_t>(cap);

    alignas(cmsghdr) uint8_t control[CMSG_SPACE(4 * sizeof(int))] = {};
    msghdr msg{};
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control;
    msg.msg_controllen = sizeof(control);

    ssize_t received = -1;
    int savedErrno = 0;
    do {
        received = recvmsg(static_cast<int>(socketFd), &msg, MSG_CMSG_CLOEXEC);
        savedErrno = errno;
    } while (received == -1 && savedErrno == EINTR);

    env->ReleaseByteArrayElements(jBuf, buf, received > 0 ? 0 : JNI_ABORT);

    if (received < 0) {
        return -savedErrno;
    }

    int receivedFd = -1;
    for (cmsghdr* cmsg = CMSG_FIRSTHDR(&msg); cmsg != nullptr;
         cmsg = CMSG_NXTHDR(&msg, cmsg)) {
        if (cmsg->cmsg_level == SOL_SOCKET && cmsg->cmsg_type == SCM_RIGHTS) {
            size_t payloadBytes = cmsg->cmsg_len - CMSG_LEN(0);
            size_t count = payloadBytes / sizeof(int);
            const uint8_t* data = CMSG_DATA(cmsg);
            for (size_t i = 0; i < count; ++i) {
                int fd = -1;
                memcpy(&fd, data + i * sizeof(int), sizeof(int));
                if (fd < 0) continue;
                if (receivedFd < 0 && jOutFd != nullptr && env->GetArrayLength(jOutFd) > 0) {
                    receivedFd = fd;
                } else {
                    close(fd);
                }
            }
        }
    }

    if ((msg.msg_flags & MSG_TRUNC) != 0) {
        if (receivedFd >= 0) close(receivedFd);
        return -EMSGSIZE;
    }

    if (receivedFd >= 0) {
        outFdValue = static_cast<jint>(receivedFd);
        env->SetIntArrayRegion(jOutFd, 0, 1, &outFdValue);
    }
    return static_cast<jint>(received);
}

extern "C" JNIEXPORT jint JNICALL
Java_com_android_systemui_widgets_WidgetsNative_nativeSendPacket(
        JNIEnv* env, jclass, jint socketFd, jbyteArray jData, jint len) {
    if (socketFd < 0 || jData == nullptr || len < 0) {
        return -EINVAL;
    }
    jsize cap = env->GetArrayLength(jData);
    if (len > cap) {
        return -EINVAL;
    }
    jbyte* data = env->GetByteArrayElements(jData, nullptr);
    if (data == nullptr) {
        return -ENOMEM;
    }
    ssize_t sent = -1;
    int savedErrno = 0;
    do {
        sent = send(static_cast<int>(socketFd), data, static_cast<size_t>(len), MSG_NOSIGNAL);
        savedErrno = errno;
    } while (sent == -1 && savedErrno == EINTR);
    env->ReleaseByteArrayElements(jData, data, JNI_ABORT);
    if (sent < 0) {
        return -savedErrno;
    }
    return sent == static_cast<ssize_t>(len) ? 0 : -EIO;
}
