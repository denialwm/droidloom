/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui;

import android.app.Service;
import android.content.Intent;
import android.os.IBinder;
import android.os.RemoteException;
import android.os.ServiceManager;
import android.os.UserHandle;
import android.util.Log;
import com.android.internal.statusbar.IStatusBarService;
import java.io.FileDescriptor;
import java.io.PrintWriter;

/** The entire resident UI service: a Binder endpoint with no windows or scheduled work. */
public class SystemUIService extends Service {
    private StatusBarCallbacks callbacks;
    private BiometricCallbacks biometrics;
    private com.android.systemui.notifications.NotificationBridge notifications;
    private com.android.systemui.media.MediaBridge media;
    private com.android.systemui.clipboard.ClipboardBridge clipboard;
    private com.android.systemui.wifi.WifiProvisioning wifi;
    private com.android.systemui.links.HostBrowser browser;
    private com.android.systemui.levels.HostVolume volume;
    private com.android.systemui.levels.HostBrightness brightness;
    private com.android.systemui.push.UnifiedPushBridge push;
    private com.android.systemui.widgets.WidgetDoorbell widgets;
    @Override public void onCreate() {
        super.onCreate();
        if (UserHandle.myUserId() != 0) return;
        callbacks = new StatusBarCallbacks();
        try {
            IStatusBarService.Stub.asInterface(ServiceManager.getService("statusbar"))
                    .registerStatusBar(callbacks);
            biometrics = new BiometricCallbacks();
            biometrics.register();
        } catch (RemoteException e) {
            throw e.rethrowFromSystemServer();
        }
        clipboard = new com.android.systemui.clipboard.ClipboardBridge(this);
        clipboard.start();
        notifications = new com.android.systemui.notifications.NotificationBridge(this);
        notifications.start();
        media = new com.android.systemui.media.MediaBridge(this);
        notifications.setHostPlayers(media::publishes);
        media.setOnPublished(notifications::refresh);
        media.start();
        wifi = new com.android.systemui.wifi.WifiProvisioning(this);
        wifi.start();
        browser = new com.android.systemui.links.HostBrowser(this);
        browser.start();
        volume = new com.android.systemui.levels.HostVolume(this);
        volume.start();
        brightness = new com.android.systemui.levels.HostBrightness(this);
        brightness.start();
        push = new com.android.systemui.push.UnifiedPushBridge(this);
        push.start();
        widgets = new com.android.systemui.widgets.WidgetDoorbell(this);
        widgets.start();
        Log.i("DroidloomSystemUI", "DROIDLOOM_SYSTEMUI_ABI=1; status bar registered; no windows");
    }
    @Override public int onStartCommand(Intent intent, int flags, int startId) {
        return START_STICKY;
    }
    @Override public void onDestroy() {
        if (clipboard != null) clipboard.close();
        if (notifications != null) notifications.close();
        if (media != null) media.close();
        if (wifi != null) wifi.close();
        if (browser != null) browser.close();
        if (volume != null) volume.close();
        if (brightness != null) brightness.close();
        if (push != null) push.close();
        if (widgets != null) widgets.close();
        super.onDestroy();
    }
    @Override public IBinder onBind(Intent intent) { return null; }
    @Override protected void dump(FileDescriptor fd, PrintWriter out, String[] args) {
        out.println("DROIDLOOM_SYSTEMUI_ABI=1;");
        out.println("statusBarRegistered=" + (callbacks != null));
        out.println("windows=0 timers=0 notificationRenderer=desktop-dbus");
        if (clipboard != null) clipboard.dump(out);
        if (notifications != null) notifications.dump(out);
        if (media != null) media.dump(out);
        if (volume != null) volume.dump(out);
        if (brightness != null) brightness.dump(out);
        if (push != null) push.dump(out);
        if (widgets != null) widgets.dump(out);
    }
}
