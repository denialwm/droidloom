/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui.push;

import android.app.Activity;
import android.app.PendingIntent;
import android.content.Intent;
import android.os.Bundle;

/**
 * Handles the `unifiedpush://link` deep link used by Android UnifiedPush v3
 * apps to select Phonewave's distributor cleanly without showing a window.
 */
public final class UnifiedPushLinkActivity extends Activity {
    @Override protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        PendingIntent pi = PendingIntent.getBroadcast(
                this,
                0,
                new Intent().setPackage("org.unifiedpush.dummy_app"),
                PendingIntent.FLAG_IMMUTABLE);
        Intent result = new Intent().putExtra("pi", pi);
        setResult(Activity.RESULT_OK, result);
        finish();
    }
}
