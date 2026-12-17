/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui.push;

import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;

/** Receives UnifiedPush distributor broadcast intents from Android apps. */
public final class UnifiedPushReceiver extends BroadcastReceiver {
    @Override public void onReceive(Context context, Intent intent) {
        UnifiedPushBridge bridge = UnifiedPushBridge.active();
        if (bridge != null) {
            bridge.handleIntent(intent);
        }
    }
}
