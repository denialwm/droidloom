/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui;

import android.app.INotificationManager;
import android.app.ITransientNotificationCallback;
import android.app.StatusBarManager;
import android.content.ComponentName;
import android.graphics.drawable.Icon;
import android.os.IBinder;
import android.os.ParcelFileDescriptor;
import android.os.RemoteException;
import android.os.ServiceManager;
import com.android.internal.statusbar.IAddTileResultCallback;
import com.android.systemui.compat.EmptyStatusBar;
import java.io.IOException;

final class StatusBarCallbacks extends EmptyStatusBar {
    @Override public void requestAddTile(int uid, ComponentName component,
            CharSequence appName, CharSequence label, Icon icon,
            IAddTileResultCallback callback) throws RemoteException {
        Unsupported.report("quick settings tile");
        if (callback != null) callback.onTileRequest(StatusBarManager.TILE_ADD_REQUEST_RESULT_TILE_NOT_ADDED);
    }
    @Override public void showToast(int uid, String packageName, IBinder token, CharSequence text,
            IBinder windowToken, int duration, ITransientNotificationCallback callback,
            int displayId) throws RemoteException {
        Unsupported.report("text toast forwarding");
        // Nothing was shown. Complete the callback and release the framework window token.
        try {
            if (callback != null) callback.onToastHidden();
        } finally {
            INotificationManager.Stub.asInterface(ServiceManager.getService("notification"))
                    .finishToken(packageName, token);
        }
    }
    @Override public void passThroughShellCommand(String[] args, ParcelFileDescriptor fd) {
        close(fd);
    }
    @Override public void dumpProto(String[] args, ParcelFileDescriptor fd) { close(fd); }
    private static void close(ParcelFileDescriptor fd) {
        if (fd != null) try { fd.close(); } catch (IOException ignored) {}
    }
}
