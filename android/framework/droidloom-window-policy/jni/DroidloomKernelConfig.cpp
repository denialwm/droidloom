// Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later
#include <jni.h>
#include <unistd.h>

// system_server's memory accounting asks whether kernel stacks are virtually
// mapped, and aborts when it cannot read /proc/config.gz. Ubuntu, Debian and
// Fedora kernels do not have that file. They do map the stacks, as x86_64 and
// arm64 kernels do by default.
static jboolean isVmapStack(JNIEnv*, jclass) { return JNI_TRUE; }

extern "C" JNIEXPORT jint JNICALL JNI_OnLoad(JavaVM* vm, void*) {
    JNIEnv* env;
    if (vm->GetEnv(reinterpret_cast<void**>(&env), JNI_VERSION_1_6) != JNI_OK) return JNI_ERR;
    if (access("/proc/config.gz", F_OK) == 0) return JNI_VERSION_1_6;
    const JNINativeMethod method = {"isVmapStack", "()Z", reinterpret_cast<void*>(isVmapStack)};
    jclass debug = env->FindClass("android/os/Debug");
    if (!debug || env->RegisterNatives(debug, &method, 1) != JNI_OK) return JNI_ERR;
    env->DeleteLocalRef(debug);
    return JNI_VERSION_1_6;
}
