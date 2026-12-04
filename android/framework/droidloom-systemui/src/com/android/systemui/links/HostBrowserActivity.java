/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui.links;

import android.app.Activity;
import android.net.Uri;
import android.os.Bundle;
import android.util.Log;
import com.android.droidloom.runtime.HostChannel;
import java.nio.charset.StandardCharsets;

/** A web browser without a window: the host's browser opens the link. */
public final class HostBrowserActivity extends Activity {
    @Override public void onCreate(Bundle state) {
        super.onCreate(state);
        Uri link = getIntent().getData();
        if (link != null) {
            Thread worker = new Thread(() -> send(link.toString()), "droidloom-link");
            worker.setDaemon(true);
            worker.start();
        }
        finish();
    }

    private static void send(String link) {
        try (HostChannel host = HostChannel.open(HostChannel.LINKS)) {
            host.getOutputStream().write(link.getBytes(StandardCharsets.UTF_8));
        } catch (Exception error) {
            Log.w("DroidloomLinks", "The host took no link: " + error.getClass().getSimpleName());
        }
    }
}
