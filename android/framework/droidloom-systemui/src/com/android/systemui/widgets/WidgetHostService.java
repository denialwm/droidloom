/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui.widgets;

import android.app.Service;
import android.appwidget.AppWidgetHost;
import android.appwidget.AppWidgetHostView;
import android.appwidget.AppWidgetManager;
import android.appwidget.AppWidgetProviderInfo;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.content.res.Configuration;
import android.graphics.PixelFormat;
import android.graphics.Rect;
import android.hardware.display.DisplayManager;
import android.os.Bundle;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.IBinder;
import android.os.Looper;
import android.os.Message;
import android.os.Messenger;
import android.os.ParcelFileDescriptor;
import android.os.Process;
import android.os.RemoteException;
import android.os.ResultReceiver;
import android.os.SystemClock;
import android.util.Base64;
import android.util.Log;
import android.util.SizeF;
import android.view.Display;
import android.view.InputDevice;
import android.view.MotionEvent;
import android.view.SurfaceControlViewHost;
import android.view.View;
import android.view.WindowManager;
import java.io.IOException;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.atomic.AtomicInteger;
import org.json.JSONArray;
import org.json.JSONObject;

/**
 * Lazy Android AppWidget host running in the isolated com.android.systemui:widgets process.
 * Renders each live widget into a born-laned SurfaceControlViewHost whose BLASTBufferQueue
 * streams frames straight to droidloom-wayland without submitting buffers to SurfaceFlinger.
 */
public final class WidgetHostService extends Service {
    private static final String TAG = "DroidloomWidgets";
    static final int HOST_ID = 0x444C5747; // "DLWG"

    static final int MSG_ATTACH_CALLBACK = 1;
    static final int MSG_HOST_PACKET = 2;
    static final int MSG_RESET_SESSION = 3;

    static final int REPLY_SEND_PACKET = 101;
    static final int REPLY_IDLE_UNBIND = 102;

    static final String KEY_JSON = "json";
    static final String KEY_FD = "fd";

    private static final int STATUS_LOADING = 0;
    private static final int STATUS_READY = 1;
    private static final int STATUS_NEEDS_SETUP = 2;
    private static final int STATUS_UNAVAILABLE = 3;
    private static final int STATUS_GONE = 4;

    private static final long IDLE_UNBIND_DELAY_MS = 30_000L;
    private static final int PREVIEW_CHUNK_BYTES = 32 * 1024;

    private static volatile AppWidgetHost activeHost;

    static AppWidgetHost getActiveHost() {
        return activeHost;
    }

    private final Handler mainHandler = new Handler(Looper.getMainLooper());
    private HandlerThread previewThread;
    private Handler previewHandler;
    private final AtomicInteger inFlightPreviews = new AtomicInteger(0);
    private final Map<String, HostedWidget> widgets = new HashMap<>();
    private final Set<String> seenInSync = new HashSet<>();
    private final Set<String> pendingSetupIds = new HashSet<>();

    private Messenger incomingMessenger;
    private Messenger replyMessenger;
    private AppWidgetManager appWidgetManager;
    private AppWidgetHost appWidgetHost;
    private WidgetStore store;
    private boolean listening;

    private final Runnable idleUnbindTask = this::maybeRequestIdleUnbind;

    private final class IncomingHandler extends Handler {
        IncomingHandler(Looper looper) {
            super(looper);
        }

        @Override
        public void handleMessage(Message msg) {
            switch (msg.what) {
                case MSG_ATTACH_CALLBACK:
                    replyMessenger = msg.replyTo;
                    break;
                case MSG_RESET_SESSION:
                    resetSession();
                    break;
                case MSG_HOST_PACKET: {
                    Bundle data = msg.getData();
                    data.setClassLoader(ParcelFileDescriptor.class.getClassLoader());
                    String json = data.getString(KEY_JSON);
                    ParcelFileDescriptor fd = data.getParcelable(KEY_FD, ParcelFileDescriptor.class);
                    handleHostPacket(json, fd);
                    break;
                }
                default:
                    super.handleMessage(msg);
            }
        }
    }

    private static final class PointerState {
        final int pointerId;
        float x;
        float y;

        PointerState(int pointerId, float x, float y) {
            this.pointerId = pointerId;
            this.x = x;
            this.y = y;
        }
    }

    private static final class MotionTracker {
        private final List<PointerState> pointers = new ArrayList<>();
        private long downTimeMs;

        void dispatchTouch(View target, int action, int pointerId, float x, float y) {
            if (target == null) return;
            long eventTime = SystemClock.uptimeMillis();
            if (action == 3) { // CANCEL
                cancel(target);
                return;
            }
            if (action == 0) { // DOWN
                int existing = findIndex(pointerId);
                if (existing >= 0) {
                    pointers.get(existing).x = x;
                    pointers.get(existing).y = y;
                    return;
                }
                if (pointers.isEmpty()) {
                    downTimeMs = eventTime;
                }
                pointers.add(new PointerState(pointerId, x, y));
                int idx = pointers.size() - 1;
                int androidAction = pointers.size() == 1
                        ? MotionEvent.ACTION_DOWN
                        : MotionEvent.ACTION_POINTER_DOWN
                                | (idx << MotionEvent.ACTION_POINTER_INDEX_SHIFT);
                sendPointers(target, androidAction, eventTime);
                return;
            }
            int idx = findIndex(pointerId);
            if (idx < 0) return;
            pointers.get(idx).x = x;
            pointers.get(idx).y = y;
            if (action == 1) { // MOVE
                sendPointers(target, MotionEvent.ACTION_MOVE, eventTime);
            } else if (action == 2) { // UP
                int androidAction = pointers.size() == 1
                        ? MotionEvent.ACTION_UP
                        : MotionEvent.ACTION_POINTER_UP
                                | (idx << MotionEvent.ACTION_POINTER_INDEX_SHIFT);
                sendPointers(target, androidAction, eventTime);
                pointers.remove(idx);
            }
        }

        void cancel(View target) {
            if (pointers.isEmpty()) return;
            if (target != null) {
                sendPointers(target, MotionEvent.ACTION_CANCEL, SystemClock.uptimeMillis());
            }
            pointers.clear();
        }

        void dispatchScroll(View target, float x, float y, float vScroll, float hScroll) {
            if (target == null) return;
            long now = SystemClock.uptimeMillis();
            MotionEvent.PointerProperties[] props = new MotionEvent.PointerProperties[] {
                    new MotionEvent.PointerProperties()
            };
            props[0].id = 0;
            props[0].toolType = MotionEvent.TOOL_TYPE_MOUSE;

            MotionEvent.PointerCoords[] coords = new MotionEvent.PointerCoords[] {
                    new MotionEvent.PointerCoords()
            };
            coords[0].x = x;
            coords[0].y = y;
            coords[0].setAxisValue(MotionEvent.AXIS_VSCROLL, vScroll);
            coords[0].setAxisValue(MotionEvent.AXIS_HSCROLL, hScroll);

            MotionEvent ev = MotionEvent.obtain(
                    now, now, MotionEvent.ACTION_SCROLL,
                    1, props, coords, 0, 0, 1f, 1f, 0, 0,
                    InputDevice.SOURCE_CLASS_POINTER, 0);
            try {
                target.dispatchGenericMotionEvent(ev);
            } finally {
                ev.recycle();
            }
        }

        private int findIndex(int pointerId) {
            for (int i = 0; i < pointers.size(); i++) {
                if (pointers.get(i).pointerId == pointerId) return i;
            }
            return -1;
        }

        private void sendPointers(View target, int androidAction, long eventTime) {
            int count = pointers.size();
            MotionEvent.PointerProperties[] props = new MotionEvent.PointerProperties[count];
            MotionEvent.PointerCoords[] coords = new MotionEvent.PointerCoords[count];
            for (int i = 0; i < count; i++) {
                PointerState p = pointers.get(i);
                props[i] = new MotionEvent.PointerProperties();
                props[i].id = p.pointerId;
                props[i].toolType = MotionEvent.TOOL_TYPE_FINGER;
                coords[i] = new MotionEvent.PointerCoords();
                coords[i].x = p.x;
                coords[i].y = p.y;
                coords[i].pressure = 1.0f;
                coords[i].size = 1.0f;
            }
            MotionEvent ev = MotionEvent.obtain(
                    downTimeMs, eventTime, androidAction,
                    count, props, coords, 0, 0, 1f, 1f, 0, 0,
                    InputDevice.SOURCE_TOUCHSCREEN, 0);
            try {
                target.dispatchTouchEvent(ev);
            } finally {
                ev.recycle();
            }
        }
    }

    private final class HostedWidget {
        final String instanceId;
        String token;
        String kind;
        int appWidgetId = AppWidgetManager.INVALID_APPWIDGET_ID;
        AppWidgetProviderInfo providerInfo;
        ParcelFileDescriptor factoryFd;
        int widthPx;
        int heightPx;
        int dpi;
        List<SizeF> sizesDp = new ArrayList<>();
        boolean live;
        boolean onLightBg;
        boolean configured;
        boolean timeSensitive;
        boolean reconfigurable;
        int lastStatus = -1;
        boolean lastSentTimeSensitive;
        boolean lastSentReconfigurable;

        SurfaceControlViewHost scvh;
        WidgetHostView hostView;
        WindowManager.LayoutParams layoutParams;
        int scvhDpi;
        final MotionTracker motion = new MotionTracker();

        HostedWidget(String instanceId, String token, String kind) {
            this.instanceId = instanceId;
            this.token = token;
            this.kind = kind;
        }

        void setFactoryFd(ParcelFileDescriptor newFd) {
            if (newFd == null) return;
            closeFactoryFd();
            this.factoryFd = newFd;
            if (token != null && !token.isEmpty()) {
                WidgetsNative.registerWidgetLaneFactory(token, newFd.getFd());
            }
        }

        void closeFactoryFd() {
            if (factoryFd != null) {
                try { factoryFd.close(); } catch (IOException ignored) {}
                factoryFd = null;
            }
        }

        void teardownSurface() {
            motion.cancel(hostView);
            if (scvh != null) {
                try {
                    scvh.release();
                } catch (Throwable error) {
                    Log.w(TAG, "SCVH release failed for " + instanceId, error);
                }
                scvh = null;
            }
            if (hostView != null) {
                hostView.setMetadataListener(null);
                hostView = null;
            }
            layoutParams = null;
            scvhDpi = 0;
        }

        void destroy() {
            teardownSurface();
            if (token != null && !token.isEmpty()) {
                WidgetsNative.unregisterWidgetLaneFactory(token);
            }
            closeFactoryFd();
        }
    }

    @Override
    public void onCreate() {
        super.onCreate();
        incomingMessenger = new Messenger(new IncomingHandler(Looper.getMainLooper()));
        previewThread = new HandlerThread("DroidloomWidgetPreviews");
        previewThread.start();
        previewHandler = new Handler(previewThread.getLooper());
        appWidgetManager = getSystemService(AppWidgetManager.class);
        store = new WidgetStore(this);
        appWidgetHost = new AppWidgetHost(this, HOST_ID) {
            @Override
            protected AppWidgetHostView onCreateView(Context context, int appWidgetId,
                    AppWidgetProviderInfo appWidget) {
                return new WidgetHostView(context);
            }
        };
        activeHost = appWidgetHost;
        Log.i(TAG, "WidgetHostService started in :widgets process");
    }

    @Override
    public IBinder onBind(Intent intent) {
        return incomingMessenger.getBinder();
    }

    @Override
    public boolean onUnbind(Intent intent) {
        stopListeningAndTrim();
        return false;
    }

    @Override
    public void onDestroy() {
        mainHandler.removeCallbacks(idleUnbindTask);
        resetSession();
        stopListeningAndTrim();
        activeHost = null;
        if (previewThread != null) {
            previewThread.quitSafely();
            previewThread = null;
            previewHandler = null;
        }
        Log.i(TAG, "WidgetHostService destroyed");
        super.onDestroy();
    }

    private void resetSession() {
        mainHandler.removeCallbacks(idleUnbindTask);
        for (HostedWidget w : widgets.values()) {
            w.destroy();
        }
        widgets.clear();
        seenInSync.clear();
        pendingSetupIds.clear();
        stopListeningAndTrim();
    }

    private void handleHostPacket(String jsonStr, ParcelFileDescriptor attachedFd) {
        boolean fdConsumed = false;
        try {
            if (jsonStr == null || jsonStr.isEmpty()) return;
            JSONObject msg = new JSONObject(jsonStr);
            String type = msg.optString("type", "");
            switch (type) {
                case "instance":
                    fdConsumed = handleInstance(msg, attachedFd);
                    break;
                case "instances_done":
                    handleInstancesDone(msg.optBoolean("authoritative", false));
                    break;
                case "configure":
                    handleConfigure(msg);
                    break;
                case "sizes":
                    handleSizes(msg);
                    break;
                case "state":
                    handleState(msg);
                    break;
                case "appearance":
                    handleAppearance(msg);
                    break;
                case "reconfigure":
                    handleReconfigure(msg);
                    break;
                case "removed":
                    handleRemoved(msg);
                    break;
                case "touch":
                    handleTouch(msg);
                    break;
                case "scroll":
                    handleScroll(msg);
                    break;
                case "request_preview":
                    handleRequestPreview(msg);
                    break;
                default:
                    Log.w(TAG, "Unknown host widget packet type: " + type);
                    break;
            }
        } catch (Exception error) {
            Log.w(TAG, "Failed handling widget packet", error);
        } finally {
            if (!fdConsumed && attachedFd != null) {
                try { attachedFd.close(); } catch (IOException ignored) {}
            }
        }
    }

    private boolean handleInstance(JSONObject msg, ParcelFileDescriptor factoryFd) {
        String instanceId = msg.optString("instance_id", "");
        String token = msg.optString("token", "");
        String kind = msg.optString("kind", "");
        if (instanceId.isEmpty() || token.isEmpty() || kind.isEmpty()) {
            return false;
        }
        cancelIdleUnbind();
        seenInSync.add(instanceId);

        boolean added = msg.optBoolean("added", false);
        int widthPx = msg.optInt("width_px", 0);
        int heightPx = msg.optInt("height_px", 0);
        int dpi = clampDpi(msg.optInt("dpi", 230));
        boolean live = msg.optBoolean("live", false);
        boolean onLightBg = msg.optBoolean("on_light_bg", false);
        List<SizeF> sizesDp = parseSizesDp(msg.optJSONArray("sizes_dp"));

        HostedWidget existing = widgets.get(instanceId);
        if (existing != null && (!kind.equals(existing.kind) || !token.equals(existing.token))) {
            existing.destroy();
            widgets.remove(instanceId);
            existing = null;
        }

        HostedWidget w = existing != null ? existing : new HostedWidget(instanceId, token, kind);
        w.widthPx = widthPx;
        w.heightPx = heightPx;
        w.dpi = dpi;
        w.live = live;
        w.onLightBg = onLightBg;
        if (!sizesDp.isEmpty()) w.sizesDp = sizesDp;

        boolean fdConsumed = false;
        if (factoryFd != null) {
            w.setFactoryFd(factoryFd);
            fdConsumed = true;
        }
        widgets.put(instanceId, w);

        AppWidgetProviderInfo info = resolveProvider(kind);
        if (info == null) {
            w.providerInfo = null;
            w.reconfigurable = false;
            sendStatus(w, STATUS_UNAVAILABLE);
            updateListeningAndIdleState();
            return fdConsumed;
        }
        w.providerInfo = info;
        boolean hasConfigure = info.configure != null;
        boolean configOptional =
                (info.widgetFeatures & AppWidgetProviderInfo.WIDGET_FEATURE_CONFIGURATION_OPTIONAL) != 0;
        boolean requiresSetup = hasConfigure && !configOptional;
        w.reconfigurable = hasConfigure
                && (info.widgetFeatures & AppWidgetProviderInfo.WIDGET_FEATURE_RECONFIGURABLE) != 0;

        WidgetStore.Binding binding = store.get(instanceId);
        boolean newlyBound = false;
        if (binding != null && kind.equals(binding.kind) && isValidBinding(binding.appWidgetId, info)) {
            w.appWidgetId = binding.appWidgetId;
            w.configured = binding.configured || !requiresSetup;
        } else {
            if (binding != null && binding.appWidgetId != AppWidgetManager.INVALID_APPWIDGET_ID) {
                try { appWidgetHost.deleteAppWidgetId(binding.appWidgetId); } catch (Exception ignored) {}
            }
            int newId = appWidgetHost.allocateAppWidgetId();
            Bundle opts = buildSizeOptions(w.sizesDp);
            boolean bound = appWidgetManager != null && appWidgetManager.bindAppWidgetIdIfAllowed(
                    newId, Process.myUserHandle(), info.provider, opts);
            if (!bound) {
                Log.w(TAG, "bindAppWidgetIdIfAllowed failed for " + kind);
                try { appWidgetHost.deleteAppWidgetId(newId); } catch (Exception ignored) {}
                sendStatus(w, STATUS_UNAVAILABLE);
                updateListeningAndIdleState();
                return fdConsumed;
            }
            w.appWidgetId = newId;
            w.configured = !requiresSetup;
            newlyBound = true;
            store.put(new WidgetStore.Binding(
                    instanceId, newId, kind, w.configured, 0, 0L));
        }

        if (!w.configured) {
            sendStatus(w, STATUS_NEEDS_SETUP);
            if (added && newlyBound) {
                launchConfigureActivity(w, false);
            }
        } else {
            sendStatus(w, STATUS_READY);
            if (w.live) {
                ensureListening();
                ensureSurfaceHost(w);
            }
        }
        updateListeningAndIdleState();
        return fdConsumed;
    }

    private void handleInstancesDone(boolean authoritative) {
        if (authoritative) {
            List<WidgetStore.Binding> expired = store.reconcileAuthoritative(
                    seenInSync, System.currentTimeMillis());
            for (WidgetStore.Binding b : expired) {
                Log.i(TAG, "Deleting expired orphan appWidgetId=" + b.appWidgetId
                        + " for " + b.instanceId);
                try { appWidgetHost.deleteAppWidgetId(b.appWidgetId); } catch (Exception ignored) {}
            }
        }
        seenInSync.clear();
        updateListeningAndIdleState();
    }

    private void handleConfigure(JSONObject msg) {
        String instanceId = msg.optString("instance_id", "");
        HostedWidget w = widgets.get(instanceId);
        if (w == null) return;
        int newW = msg.optInt("width_px", w.widthPx);
        int newH = msg.optInt("height_px", w.heightPx);
        int newDpi = clampDpi(msg.optInt("dpi", w.dpi));
        List<SizeF> sizes = parseSizesDp(msg.optJSONArray("sizes_dp"));

        boolean dpiChanged = newDpi != w.dpi;
        w.widthPx = newW;
        w.heightPx = newH;
        w.dpi = newDpi;
        if (!sizes.isEmpty()) w.sizesDp = sizes;

        if (!w.configured || w.providerInfo == null) return;
        if (w.scvh == null) {
            if (w.live) {
                ensureListening();
                ensureSurfaceHost(w);
            }
            return;
        }
        if (dpiChanged) {
            w.teardownSurface();
            if (w.live) {
                ensureSurfaceHost(w);
            }
            return;
        }
        if (w.live && w.widthPx > 0 && w.heightPx > 0) {
            w.layoutParams.width = w.widthPx;
            w.layoutParams.height = w.heightPx;
            w.scvh.relayout(w.layoutParams);
            applyWidgetSizes(w);
        }
    }

    private void handleSizes(JSONObject msg) {
        String instanceId = msg.optString("instance_id", "");
        HostedWidget w = widgets.get(instanceId);
        if (w == null) return;
        List<SizeF> sizes = parseSizesDp(msg.optJSONArray("sizes_dp"));
        if (sizes.isEmpty()) return;
        w.sizesDp = sizes;
        if (w.hostView != null && w.live) {
            applyWidgetSizes(w);
        }
    }

    private void handleState(JSONObject msg) {
        String instanceId = msg.optString("instance_id", "");
        HostedWidget w = widgets.get(instanceId);
        if (w == null) return;
        boolean nextLive = msg.optBoolean("live", false);
        if (w.live == nextLive && (!nextLive || w.scvh != null || !w.configured)) {
            updateListeningAndIdleState();
            return;
        }
        w.live = nextLive;
        if (!nextLive) {
            w.motion.cancel(w.hostView);
            if (w.hostView != null) {
                w.hostView.setVisibility(View.INVISIBLE);
            }
        } else if (w.configured && w.providerInfo != null) {
            cancelIdleUnbind();
            ensureListening();
            if (w.scvh == null || w.scvhDpi != w.dpi) {
                w.teardownSurface();
                ensureSurfaceHost(w);
            } else {
                w.hostView.setVisibility(View.VISIBLE);
                if (w.widthPx > 0 && w.heightPx > 0) {
                    w.layoutParams.width = w.widthPx;
                    w.layoutParams.height = w.heightPx;
                    w.scvh.relayout(w.layoutParams);
                    applyWidgetSizes(w);
                }
            }
        }
        updateListeningAndIdleState();
    }

    private void handleAppearance(JSONObject msg) {
        String instanceId = msg.optString("instance_id", "");
        HostedWidget w = widgets.get(instanceId);
        if (w == null) return;
        w.onLightBg = msg.optBoolean("on_light_bg", false);
        if (w.hostView != null) {
            w.hostView.setOnLightBackground(w.onLightBg);
        }
    }

    private void handleReconfigure(JSONObject msg) {
        String instanceId = msg.optString("instance_id", "");
        HostedWidget w = widgets.get(instanceId);
        if (w == null || w.providerInfo == null || w.providerInfo.configure == null) return;
        cancelIdleUnbind();
        launchConfigureActivity(w, w.configured);
    }

    private void handleRemoved(JSONObject msg) {
        String instanceId = msg.optString("instance_id", "");
        if (instanceId.isEmpty()) return;
        pendingSetupIds.remove(instanceId);
        HostedWidget w = widgets.remove(instanceId);
        if (w != null) {
            int id = w.appWidgetId;
            w.destroy();
            if (id != AppWidgetManager.INVALID_APPWIDGET_ID) {
                try { appWidgetHost.deleteAppWidgetId(id); } catch (Exception ignored) {}
            }
        }
        WidgetStore.Binding removed = store.remove(instanceId);
        if (removed != null && (w == null || removed.appWidgetId != w.appWidgetId)) {
            try { appWidgetHost.deleteAppWidgetId(removed.appWidgetId); } catch (Exception ignored) {}
        }
        updateListeningAndIdleState();
    }

    private void handleTouch(JSONObject msg) {
        HostedWidget w = widgets.get(msg.optString("instance_id", ""));
        if (w == null || w.hostView == null || !w.live) return;
        int action = msg.optInt("action", -1);
        int pointerId = msg.optInt("pointer_id", 0);
        float x = (float) msg.optDouble("x", 0.0);
        float y = (float) msg.optDouble("y", 0.0);
        w.motion.dispatchTouch(w.hostView, action, pointerId, x, y);
    }

    private void handleScroll(JSONObject msg) {
        HostedWidget w = widgets.get(msg.optString("instance_id", ""));
        if (w == null || w.hostView == null || !w.live) return;
        float x = (float) msg.optDouble("x", 0.0);
        float y = (float) msg.optDouble("y", 0.0);
        float vScroll = (float) msg.optDouble("v_scroll", 0.0);
        float hScroll = (float) msg.optDouble("h_scroll", 0.0);
        w.motion.dispatchScroll(w.hostView, x, y, vScroll, hScroll);
    }

    private void handleRequestPreview(JSONObject msg) {
        long serial = msg.optLong("serial", 0L);
        String kind = msg.optString("kind", "");
        int widthPx = msg.optInt("width_px", 240);
        int heightPx = msg.optInt("height_px", 120);
        int dpi = clampDpi(msg.optInt("dpi", 230));
        if (kind.isEmpty()) return;

        cancelIdleUnbind();
        Handler worker = previewHandler;
        if (worker == null) {
            sendPreviewFailed(serial, kind);
            return;
        }
        inFlightPreviews.incrementAndGet();
        worker.post(() -> {
            try {
                WidgetPreviewRenderer.Result res = WidgetPreviewRenderer.render(
                        this, kind, widthPx, heightPx, dpi);
                if (res == null || res.pngBytes == null || res.pngBytes.length == 0) {
                    mainHandler.post(() -> sendPreviewFailed(serial, kind));
                    return;
                }
                int total = (res.pngBytes.length + PREVIEW_CHUNK_BYTES - 1) / PREVIEW_CHUNK_BYTES;
                for (int seq = 0; seq < total; seq++) {
                    int off = seq * PREVIEW_CHUNK_BYTES;
                    int len = Math.min(PREVIEW_CHUNK_BYTES, res.pngBytes.length - off);
                    String chunkB64 = Base64.encodeToString(res.pngBytes, off, len, Base64.NO_WRAP);
                    final int chunkSeq = seq;
                    final int chunkTotal = total;
                    mainHandler.post(() -> sendPreviewChunk(
                            serial, kind, res.previewKey, widthPx, heightPx,
                            chunkSeq, chunkTotal, chunkB64));
                }
            } catch (Throwable error) {
                Log.w(TAG, "Preview worker failed for " + kind, error);
                mainHandler.post(() -> sendPreviewFailed(serial, kind));
            } finally {
                inFlightPreviews.decrementAndGet();
                mainHandler.post(this::updateListeningAndIdleState);
            }
        });
    }

    private void launchConfigureActivity(HostedWidget w, boolean isReconfigure) {
        pendingSetupIds.add(w.instanceId);
        ResultReceiver receiver = new ResultReceiver(mainHandler) {
            @Override
            protected void onReceiveResult(int resultCode, Bundle resultData) {
                pendingSetupIds.remove(w.instanceId);
                HostedWidget current = widgets.get(w.instanceId);
                if (current == null || current.appWidgetId != w.appWidgetId) {
                    updateListeningAndIdleState();
                    return;
                }
                if (resultCode == WidgetSetupActivity.RESULT_CONFIGURED) {
                    current.configured = true;
                    store.put(new WidgetStore.Binding(
                            current.instanceId, current.appWidgetId, current.kind, true, 0, 0L));
                    sendStatus(current, STATUS_READY);
                    if (current.live) {
                        ensureListening();
                        ensureSurfaceHost(current);
                    }
                } else if (resultCode == WidgetSetupActivity.RESULT_NEEDS_SETUP) {
                    if (!current.configured) {
                        sendStatus(current, STATUS_NEEDS_SETUP);
                    }
                } else {
                    if (!isReconfigure && !current.configured) {
                        sendStatus(current, STATUS_GONE);
                    }
                }
                updateListeningAndIdleState();
            }
        };
        Intent intent = new Intent(this, WidgetSetupActivity.class);
        intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
        intent.putExtra(WidgetSetupActivity.EXTRA_INSTANCE_ID, w.instanceId);
        intent.putExtra(WidgetSetupActivity.EXTRA_APP_WIDGET_ID, w.appWidgetId);
        intent.putExtra(WidgetSetupActivity.EXTRA_IS_RECONFIGURE, isReconfigure);
        intent.putExtra(WidgetSetupActivity.EXTRA_RESULT_RECEIVER, receiver);
        try {
            startActivity(intent);
        } catch (Exception error) {
            pendingSetupIds.remove(w.instanceId);
            Log.w(TAG, "Could not launch WidgetSetupActivity for " + w.instanceId, error);
            if (!w.configured) sendStatus(w, STATUS_NEEDS_SETUP);
        }
    }

    private void ensureSurfaceHost(HostedWidget w) {
        if (w.scvh != null || !w.live || !w.configured || w.providerInfo == null) return;
        if (w.widthPx <= 0 || w.heightPx <= 0 || w.factoryFd == null) return;

        if (!WidgetsNative.registerWidgetLaneFactory(w.token, w.factoryFd.getFd())) {
            Log.w(TAG, "Widget lane factory registration failed for " + w.instanceId);
        }

        DisplayManager dm = getSystemService(DisplayManager.class);
        Display display = dm == null ? null : dm.getDisplay(Display.DEFAULT_DISPLAY);
        if (display == null) {
            Log.w(TAG, "Default display unavailable for widget " + w.instanceId);
            return;
        }
        Context displayCtx = createDisplayContext(display);
        Configuration cfg = new Configuration(displayCtx.getResources().getConfiguration());
        cfg.densityDpi = w.dpi;
        Context sizedCtx = displayCtx.createConfigurationContext(cfg);

        WidgetHostView view = (WidgetHostView) appWidgetHost.createView(
                sizedCtx, w.appWidgetId, w.providerInfo);
        view.setOnLightBackground(w.onLightBg);
        view.setMetadataListener((timeSensitive, vertical, horizontal) -> {
            w.timeSensitive = timeSensitive;
            sendStatus(w, w.configured ? STATUS_READY : STATUS_NEEDS_SETUP);
            sendGestureRegions(w.instanceId, vertical, horizontal);
        });

        WindowManager.LayoutParams lp = new WindowManager.LayoutParams(
                w.widthPx, w.heightPx,
                WindowManager.LayoutParams.TYPE_APPLICATION,
                WindowManager.LayoutParams.FLAG_HARDWARE_ACCELERATED
                        | WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE,
                PixelFormat.TRANSLUCENT);
        lp.renderingHints |= WindowManager.LayoutParams.RENDERING_HINT_FORCE_HARDWARE_ACCELERATED;
        lp.inputFeatures |= WindowManager.LayoutParams.INPUT_FEATURE_NO_INPUT_CHANNEL;
        lp.setTitle("DroidloomWidget-" + w.token);

        SurfaceControlViewHost scvh = new SurfaceControlViewHost(sizedCtx, display, (IBinder) null);
        w.scvh = scvh;
        w.hostView = view;
        w.layoutParams = lp;
        w.scvhDpi = w.dpi;

        scvh.setView(view, lp);
        applyWidgetSizes(w);
        view.post(view::inspectAndReport);
    }

    private void applyWidgetSizes(HostedWidget w) {
        if (w.hostView == null || w.sizesDp.isEmpty()) return;
        Bundle opts = buildSizeOptions(w.sizesDp);
        w.hostView.updateAppWidgetSize(opts, new ArrayList<>(w.sizesDp));
    }

    private static Bundle buildSizeOptions(List<SizeF> sizesDp) {
        Bundle opts = new Bundle();
        if (!sizesDp.isEmpty()) {
            float minW = Float.MAX_VALUE;
            float minH = Float.MAX_VALUE;
            float maxW = 0f;
            float maxH = 0f;
            for (SizeF s : sizesDp) {
                minW = Math.min(minW, s.getWidth());
                minH = Math.min(minH, s.getHeight());
                maxW = Math.max(maxW, s.getWidth());
                maxH = Math.max(maxH, s.getHeight());
            }
            opts.putInt(AppWidgetManager.OPTION_APPWIDGET_MIN_WIDTH, Math.round(minW));
            opts.putInt(AppWidgetManager.OPTION_APPWIDGET_MIN_HEIGHT, Math.round(minH));
            opts.putInt(AppWidgetManager.OPTION_APPWIDGET_MAX_WIDTH, Math.round(maxW));
            opts.putInt(AppWidgetManager.OPTION_APPWIDGET_MAX_HEIGHT, Math.round(maxH));
        }
        return opts;
    }

    private AppWidgetProviderInfo resolveProvider(String kind) {
        ComponentName component = WidgetCatalog.parseKind(kind);
        if (component == null || appWidgetManager == null) return null;
        List<AppWidgetProviderInfo> providers =
                appWidgetManager.getInstalledProvidersForProfile(Process.myUserHandle());
        for (AppWidgetProviderInfo info : providers) {
            if (info != null && component.equals(info.provider)) {
                return info;
            }
        }
        return null;
    }

    private boolean isValidBinding(int appWidgetId, AppWidgetProviderInfo expected) {
        if (appWidgetId == AppWidgetManager.INVALID_APPWIDGET_ID || appWidgetManager == null) {
            return false;
        }
        AppWidgetProviderInfo actual = appWidgetManager.getAppWidgetInfo(appWidgetId);
        return actual != null && expected.provider.equals(actual.provider);
    }

    private boolean hasAnyLiveWidget() {
        for (HostedWidget w : widgets.values()) {
            if (w.live) return true;
        }
        return false;
    }

    private void ensureListening() {
        if (listening || appWidgetHost == null) return;
        try {
            appWidgetHost.startListening();
            listening = true;
        } catch (Exception error) {
            Log.w(TAG, "AppWidgetHost.startListening failed", error);
        }
    }

    private void stopListeningAndTrim() {
        if (listening && appWidgetHost != null) {
            try {
                appWidgetHost.stopListening();
            } catch (Exception error) {
                Log.w(TAG, "AppWidgetHost.stopListening failed", error);
            }
            listening = false;
        }
        onTrimMemory(TRIM_MEMORY_COMPLETE);
    }

    private void updateListeningAndIdleState() {
        if (hasAnyLiveWidget()) {
            cancelIdleUnbind();
            ensureListening();
        } else {
            stopListeningAndTrim();
            if (inFlightPreviews.get() == 0 && pendingSetupIds.isEmpty()) {
                scheduleIdleUnbind();
            }
        }
    }

    private void scheduleIdleUnbind() {
        mainHandler.removeCallbacks(idleUnbindTask);
        mainHandler.postDelayed(idleUnbindTask, IDLE_UNBIND_DELAY_MS);
    }

    private void cancelIdleUnbind() {
        mainHandler.removeCallbacks(idleUnbindTask);
    }

    private void maybeRequestIdleUnbind() {
        if (hasAnyLiveWidget() || inFlightPreviews.get() > 0 || !pendingSetupIds.isEmpty()) {
            return;
        }
        for (HostedWidget w : widgets.values()) {
            w.teardownSurface();
        }
        stopListeningAndTrim();
        Messenger reply = replyMessenger;
        if (reply != null) {
            try {
                reply.send(Message.obtain(null, REPLY_IDLE_UNBIND));
            } catch (RemoteException ignored) {
            }
        }
    }

    private void sendStatus(HostedWidget w, int status) {
        if (w.lastStatus == status
                && w.lastSentTimeSensitive == w.timeSensitive
                && w.lastSentReconfigurable == w.reconfigurable) {
            return;
        }
        w.lastStatus = status;
        w.lastSentTimeSensitive = w.timeSensitive;
        w.lastSentReconfigurable = w.reconfigurable;
        try {
            JSONObject obj = new JSONObject();
            obj.put("type", "widget_status");
            obj.put("instance_id", w.instanceId);
            obj.put("status", status);
            obj.put("time_sensitive", w.timeSensitive);
            obj.put("reconfigurable", w.reconfigurable);
            sendToDoorbell(obj.toString());
        } catch (Exception error) {
            Log.w(TAG, "Failed encoding widget_status", error);
        }
    }

    private void sendGestureRegions(String instanceId, List<Rect> vertical, List<Rect> horizontal) {
        try {
            JSONObject obj = new JSONObject();
            obj.put("type", "widget_gesture_regions");
            obj.put("instance_id", instanceId);
            obj.put("vertical", encodeRects(vertical));
            obj.put("horizontal", encodeRects(horizontal));
            sendToDoorbell(obj.toString());
        } catch (Exception error) {
            Log.w(TAG, "Failed encoding widget_gesture_regions", error);
        }
    }

    private void sendPreviewChunk(long serial, String kind, String previewKey,
            int widthPx, int heightPx, int seq, int total, String dataB64) {
        try {
            JSONObject obj = new JSONObject();
            obj.put("type", "preview_chunk");
            obj.put("serial", serial);
            obj.put("kind", kind);
            obj.put("preview_key", previewKey);
            obj.put("width", widthPx);
            obj.put("height", heightPx);
            obj.put("seq", seq);
            obj.put("total", total);
            obj.put("data_base64", dataB64);
            sendToDoorbell(obj.toString());
        } catch (Exception error) {
            Log.w(TAG, "Failed encoding preview_chunk", error);
        }
    }

    private void sendPreviewFailed(long serial, String kind) {
        try {
            JSONObject obj = new JSONObject();
            obj.put("type", "preview_failed");
            obj.put("serial", serial);
            obj.put("kind", kind);
            sendToDoorbell(obj.toString());
        } catch (Exception error) {
            Log.w(TAG, "Failed encoding preview_failed", error);
        }
    }

    private void sendToDoorbell(String json) {
        Messenger reply = replyMessenger;
        if (reply == null) return;
        Message msg = Message.obtain(null, REPLY_SEND_PACKET);
        Bundle b = new Bundle();
        b.putString(KEY_JSON, json);
        msg.setData(b);
        try {
            reply.send(msg);
        } catch (RemoteException error) {
            Log.w(TAG, "Failed sending packet back to WidgetDoorbell", error);
        }
    }

    private static JSONArray encodeRects(List<Rect> rects) {
        JSONArray arr = new JSONArray();
        for (Rect r : rects) {
            if (r.width() <= 0 || r.height() <= 0) continue;
            JSONArray item = new JSONArray();
            item.put(r.left);
            item.put(r.top);
            item.put(r.width());
            item.put(r.height());
            arr.put(item);
        }
        return arr;
    }

    private static List<SizeF> parseSizesDp(JSONArray arr) {
        List<SizeF> out = new ArrayList<>();
        if (arr == null) return out;
        for (int i = 0; i < arr.length(); i++) {
            JSONArray pair = arr.optJSONArray(i);
            if (pair == null || pair.length() < 2) continue;
            float w = (float) pair.optDouble(0, 0.0);
            float h = (float) pair.optDouble(1, 0.0);
            if (w > 0f && h > 0f) {
                out.add(new SizeF(w, h));
            }
        }
        return out;
    }

    private static int clampDpi(int dpi) {
        if (dpi < 120) return 120;
        if (dpi > 960) return 960;
        return dpi;
    }
}
