/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui.widgets;

import android.app.ActivityThread;
import android.os.Build;
import android.os.ParcelFileDescriptor;
import android.util.Log;
import java.io.FileDescriptor;
import java.io.IOException;

/** JNI bridge for widget lane-factory registration and SEQPACKET + SCM_RIGHTS I/O. */
final class WidgetsNative {
    private static final String TAG = "DroidloomWidgets";
    private static volatile boolean loaded;

    static {
        try {
            // By its path inside this APK, not by name: Android decides whether a
            // system app has native libraries only on its first start and when
            // its version changes. Data from before SystemUI had this library
            // says it has none, and a lookup by name then never finds it.
            System.load(ActivityThread.currentApplication().getApplicationInfo().sourceDir
                    + "!/lib/" + Build.SUPPORTED_64_BIT_ABIS[0] + "/libdroidloom_widgets_jni.so");
            loaded = true;
        } catch (UnsatisfiedLinkError error) {
            Log.e(TAG, "Failed to load libdroidloom_widgets_jni.so", error);
            loaded = false;
        }
    }

    static boolean isLoaded() {
        return loaded;
    }

    static boolean registerWidgetLaneFactory(String token, int factoryFd) {
        if (!loaded || token == null || factoryFd < 0) return false;
        return nativeRegisterWidgetLaneFactory(token, factoryFd) == 0;
    }

    static void unregisterWidgetLaneFactory(String token) {
        if (!loaded || token == null) return;
        nativeUnregisterWidgetLaneFactory(token);
    }

    static final class Packet {
        final byte[] payload;
        final int length;
        final ParcelFileDescriptor fd;

        Packet(byte[] payload, int length, ParcelFileDescriptor fd) {
            this.payload = payload;
            this.length = length;
            this.fd = fd;
        }
    }

    /** Reads one SEQPACKET datagram and optional SCM_RIGHTS fd, or null on EOF. */
    static Packet recvPacket(FileDescriptor socketFd, byte[] buffer) throws IOException {
        if (!loaded) throw new IOException("libdroidloom_widgets_jni unavailable");
        int[] outFd = new int[] {-1};
        int rc = nativeRecvPacket(socketFd.getInt$(), buffer, outFd);
        if (rc == 0) {
            if (outFd[0] >= 0) {
                try { ParcelFileDescriptor.adoptFd(outFd[0]).close(); } catch (IOException ignored) {}
            }
            return null;
        }
        if (rc < 0) {
            if (outFd[0] >= 0) {
                try { ParcelFileDescriptor.adoptFd(outFd[0]).close(); } catch (IOException ignored) {}
            }
            throw new IOException("recvmsg failed: errno=" + (-rc));
        }
        ParcelFileDescriptor pfd = outFd[0] >= 0 ? ParcelFileDescriptor.adoptFd(outFd[0]) : null;
        return new Packet(buffer, rc, pfd);
    }

    static void sendPacket(FileDescriptor socketFd, byte[] data, int len) throws IOException {
        if (!loaded) throw new IOException("libdroidloom_widgets_jni unavailable");
        int rc = nativeSendPacket(socketFd.getInt$(), data, len);
        if (rc < 0) {
            throw new IOException("send failed: errno=" + (-rc));
        }
    }

    private static native int nativeRegisterWidgetLaneFactory(String token, int factoryFd);
    private static native void nativeUnregisterWidgetLaneFactory(String token);
    private static native int nativeRecvPacket(int socketFd, byte[] buf, int[] outFd);
    private static native int nativeSendPacket(int socketFd, byte[] data, int len);

    private WidgetsNative() {}
}
