/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui.links;

import android.content.BroadcastReceiver;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.pm.PackageManager;
import android.content.pm.ResolveInfo;
import android.net.Uri;
import android.util.Log;

/**
 * Offers the host's browser to Android while no Android browser is installed.
 * Android itself still gives an app its own verified links: it looks for a
 * browser only for the rest.
 */
public final class HostBrowser {
    private final Context context;
    private final ComponentName activity;
    private final BroadcastReceiver packages = new BroadcastReceiver() {
        @Override public void onReceive(Context context, Intent intent) {
            Uri changed = intent.getData();
            if (changed != null && !context.getPackageName().equals(changed.getSchemeSpecificPart()))
                update();
        }
    };

    public HostBrowser(Context context) {
        this.context = context;
        activity = new ComponentName(context, HostBrowserActivity.class);
    }

    public void start() {
        IntentFilter filter = new IntentFilter();
        filter.addAction(Intent.ACTION_PACKAGE_ADDED);
        filter.addAction(Intent.ACTION_PACKAGE_REMOVED);
        filter.addAction(Intent.ACTION_PACKAGE_CHANGED);
        filter.addDataScheme("package");
        context.registerReceiver(packages, filter);
        update();
    }

    public void close() { context.unregisterReceiver(packages); }

    private void update() {
        PackageManager manager = context.getPackageManager();
        int state = androidBrowser(manager) ? PackageManager.COMPONENT_ENABLED_STATE_DISABLED
                : PackageManager.COMPONENT_ENABLED_STATE_ENABLED;
        if (manager.getComponentEnabledSetting(activity) == state) return;
        manager.setComponentEnabledSetting(activity, state, PackageManager.DONT_KILL_APP);
        Log.i("DroidloomLinks", "web links open in the "
                + (state == PackageManager.COMPONENT_ENABLED_STATE_ENABLED ? "host's" : "Android")
                + " browser");
    }

    /** An app that opens any web address, as Android's browser role asks. */
    private boolean androidBrowser(PackageManager manager) {
        Intent web = new Intent(Intent.ACTION_VIEW, Uri.fromParts("http", "", null))
                .addCategory(Intent.CATEGORY_BROWSABLE);
        int flags = PackageManager.MATCH_ALL | PackageManager.MATCH_DIRECT_BOOT_AWARE
                | PackageManager.MATCH_DIRECT_BOOT_UNAWARE;
        for (ResolveInfo candidate : manager.queryIntentActivities(web, flags)) {
            if (candidate.handleAllWebDataURI
                    && !context.getPackageName().equals(candidate.activityInfo.packageName)) return true;
        }
        return false;
    }
}
