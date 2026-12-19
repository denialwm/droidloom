/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui.widgets;

import android.app.Activity;
import android.appwidget.AppWidgetHost;
import android.appwidget.AppWidgetManager;
import android.content.ActivityNotFoundException;
import android.content.Intent;
import android.os.Bundle;
import android.os.ResultReceiver;
import android.os.SystemClock;
import android.util.Log;

/**
 * Translucent trampoline in :widgets that launches an AppWidget provider's
 * configuration activity via AppWidgetHost.startAppWidgetConfigureActivityForResult.
 * DroidloomTaskBackend keeps this task unpublished while this trampoline is on top,
 * then publishes the task under the provider's package once the config activity starts.
 */
public final class WidgetSetupActivity extends Activity {
    private static final String TAG = "DroidloomWidgets";
    static final String EXTRA_INSTANCE_ID = "instance_id";
    static final String EXTRA_APP_WIDGET_ID = "app_widget_id";
    static final String EXTRA_IS_RECONFIGURE = "is_reconfigure";
    static final String EXTRA_RESULT_RECEIVER = "result_receiver";

    static final int RESULT_CONFIGURED = 1;
    static final int RESULT_NEEDS_SETUP = 2;
    static final int RESULT_USER_CANCELED = 3;

    private static final int REQ_CONFIGURE = 1001;
    private static final long IMMEDIATE_CANCEL_MS = 500L;

    private String instanceId;
    private int appWidgetId = AppWidgetManager.INVALID_APPWIDGET_ID;
    private boolean isReconfigure;
    private ResultReceiver receiver;
    private long launchUptimeMs;
    private boolean reported;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        Intent intent = getIntent();
        instanceId = intent.getStringExtra(EXTRA_INSTANCE_ID);
        appWidgetId = intent.getIntExtra(EXTRA_APP_WIDGET_ID, AppWidgetManager.INVALID_APPWIDGET_ID);
        isReconfigure = intent.getBooleanExtra(EXTRA_IS_RECONFIGURE, false);
        receiver = intent.getParcelableExtra(EXTRA_RESULT_RECEIVER, ResultReceiver.class);

        if (instanceId == null || appWidgetId == AppWidgetManager.INVALID_APPWIDGET_ID) {
            finishWith(RESULT_USER_CANCELED);
            return;
        }

        if (savedInstanceState != null) {
            launchUptimeMs = savedInstanceState.getLong("launch_uptime_ms", SystemClock.uptimeMillis());
            reported = savedInstanceState.getBoolean("reported", false);
            return;
        }

        AppWidgetHost host = WidgetHostService.getActiveHost();
        if (host == null) {
            host = new AppWidgetHost(getApplicationContext(), WidgetHostService.HOST_ID);
        }
        launchUptimeMs = SystemClock.uptimeMillis();
        try {
            host.startAppWidgetConfigureActivityForResult(
                    this, appWidgetId, 0, REQ_CONFIGURE, null);
        } catch (ActivityNotFoundException | SecurityException | IllegalArgumentException error) {
            Log.w(TAG, "Widget configure launch failed for " + instanceId, error);
            finishWith(RESULT_NEEDS_SETUP);
        }
    }

    @Override
    protected void onSaveInstanceState(Bundle outState) {
        super.onSaveInstanceState(outState);
        outState.putLong("launch_uptime_ms", launchUptimeMs);
        outState.putBoolean("reported", reported);
    }

    @Override
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        super.onActivityResult(requestCode, resultCode, data);
        if (requestCode != REQ_CONFIGURE) return;
        if (resultCode == RESULT_OK) {
            finishWith(RESULT_CONFIGURED);
            return;
        }
        long elapsed = SystemClock.uptimeMillis() - launchUptimeMs;
        if (!isReconfigure && elapsed < IMMEDIATE_CANCEL_MS) {
            // Providers whose configure activity forces a new task (singleTask/singleInstance
            // or NEW_TASK) receive an immediate RESULT_CANCELED before user interaction.
            // Keep the widget in needs_setup rather than treating it as a user cancel.
            Log.i(TAG, "Immediate cancel (" + elapsed + " ms) for " + instanceId
                    + "; keeping needs_setup");
            finishWith(RESULT_NEEDS_SETUP);
            return;
        }
        finishWith(RESULT_USER_CANCELED);
    }

    @Override
    protected void onDestroy() {
        if (!reported && !isChangingConfigurations()) {
            sendReport(RESULT_USER_CANCELED);
        }
        super.onDestroy();
    }

    private void finishWith(int code) {
        sendReport(code);
        finish();
        overridePendingTransition(0, 0);
    }

    private void sendReport(int code) {
        if (reported) return;
        reported = true;
        if (receiver != null) {
            Bundle data = new Bundle();
            data.putString(EXTRA_INSTANCE_ID, instanceId);
            data.putInt(EXTRA_APP_WIDGET_ID, appWidgetId);
            data.putBoolean(EXTRA_IS_RECONFIGURE, isReconfigure);
            receiver.send(code, data);
        }
    }
}
