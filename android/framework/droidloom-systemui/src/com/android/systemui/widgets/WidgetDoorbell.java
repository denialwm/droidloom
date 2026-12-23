/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui.widgets;

import android.content.BroadcastReceiver;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.ServiceConnection;
import android.os.Bundle;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.IBinder;
import android.os.Message;
import android.os.Messenger;
import android.os.ParcelFileDescriptor;
import android.os.RemoteException;
import android.os.SystemClock;
import android.os.UserManager;
import android.util.Log;
import com.android.droidloom.runtime.HostChannel;
import java.io.IOException;
import java.io.PrintWriter;
import java.nio.charset.StandardCharsets;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.atomic.AtomicLong;
import org.json.JSONObject;

/**
 * Resident idle doorbell inside SystemUIService (com.android.systemui).
 * Owns HostChannel.WIDGETS (channel 9, SOCK_SEQPACKET), answers catalog refreshes
 * directly without spawning :widgets, and lazily binds/unbinds WidgetHostService
 * (:widgets) only after ACTION_USER_UNLOCKED when placed widgets or previews need it.
 */
public final class WidgetDoorbell {
    private static final String TAG = "DroidloomWidgets";
    private static final int MAX_PACKET = 65_536;
    private static final double DEFAULT_DPI_PER_SCALE = 230.0;

    private static final class CachedInstance {
        final String instanceId;
        JSONObject instanceJson;
        ParcelFileDescriptor factoryFd;
        JSONObject lastConfigure;
        JSONObject lastSizes;
        JSONObject lastAppearance;
        boolean live;
        boolean pendingAdded;

        CachedInstance(String instanceId, JSONObject instanceJson, ParcelFileDescriptor factoryFd) {
            this.instanceId = instanceId;
            this.instanceJson = instanceJson;
            this.factoryFd = factoryFd;
            this.live = instanceJson.optBoolean("live", false);
            this.pendingAdded = instanceJson.optBoolean("added", false);
        }

        void closeFd() {
            if (factoryFd != null) {
                try { factoryFd.close(); } catch (IOException ignored) {}
                factoryFd = null;
            }
        }
    }

    private static final class QueuedPacket {
        final String json;
        final ParcelFileDescriptor fd;

        QueuedPacket(String json, ParcelFileDescriptor fd) {
            this.json = json;
            this.fd = fd;
        }

        void closeFd() {
            if (fd != null) {
                try { fd.close(); } catch (IOException ignored) {}
            }
        }
    }

    private final Context context;
    private final Object lock = new Object();
    private final Map<String, CachedInstance> cachedInstances = new LinkedHashMap<>();
    private final ArrayDeque<QueuedPacket> pendingToService = new ArrayDeque<>();
    private final AtomicLong catalogGeneration = new AtomicLong(0);

    private HandlerThread controlThread;
    private Handler controlHandler;
    private Messenger replyMessenger;
    private Thread readerThread;

    private volatile boolean closed;
    private volatile boolean userUnlocked;
    private volatile double dpiPerScale = DEFAULT_DPI_PER_SCALE;
    private volatile HostChannel activeChannel;

    private boolean bindingRequested;
    private Messenger serviceMessenger;
    private boolean sawInstancesDone;
    private boolean lastInstancesAuthoritative;
    private boolean catalogPendingAfterUnlock;
    private boolean receiversRegistered;

    private final BroadcastReceiver unlockReceiver = new BroadcastReceiver() {
        @Override
        public void onReceive(Context ctx, Intent intent) {
            if (Intent.ACTION_USER_UNLOCKED.equals(intent.getAction())) {
                onUserUnlocked();
            }
        }
    };

    private final BroadcastReceiver catalogReceiver = new BroadcastReceiver() {
        @Override
        public void onReceive(Context ctx, Intent intent) {
            if (userUnlocked && activeChannel != null) {
                scheduleCatalogPublish();
            }
        }
    };

    private final ServiceConnection serviceConnection = new ServiceConnection() {
        @Override
        public void onServiceConnected(ComponentName name, IBinder binder) {
            controlHandler.post(() -> onWidgetServiceConnected(binder));
        }

        @Override
        public void onServiceDisconnected(ComponentName name) {
            controlHandler.post(WidgetDoorbell.this::onWidgetServiceDisconnected);
        }
    };

    public WidgetDoorbell(Context context) {
        this.context = context;
    }

    public void start() {
        // Nothing can be read from the host without it: connecting would only
        // repeat for as long as Android runs.
        if (!WidgetsNative.isLoaded()) return;
        controlThread = new HandlerThread("DroidloomWidgetControl");
        controlThread.start();
        controlHandler = new Handler(controlThread.getLooper());
        replyMessenger = new Messenger(new Handler(controlThread.getLooper()) {
            @Override
            public void handleMessage(Message msg) {
                if (msg.what == WidgetHostService.REPLY_SEND_PACKET) {
                    String json = msg.getData().getString(WidgetHostService.KEY_JSON);
                    if (json != null) sendPacket(json);
                } else if (msg.what == WidgetHostService.REPLY_IDLE_UNBIND) {
                    handleIdleUnbind();
                }
            }
        });

        UserManager um = context.getSystemService(UserManager.class);
        userUnlocked = um != null && um.isUserUnlocked();

        IntentFilter unlockFilter = new IntentFilter(Intent.ACTION_USER_UNLOCKED);
        context.registerReceiver(unlockReceiver, unlockFilter, Context.RECEIVER_NOT_EXPORTED);

        IntentFilter pkgFilter = new IntentFilter();
        pkgFilter.addAction(Intent.ACTION_PACKAGE_ADDED);
        pkgFilter.addAction(Intent.ACTION_PACKAGE_REMOVED);
        pkgFilter.addAction(Intent.ACTION_PACKAGE_CHANGED);
        pkgFilter.addAction(Intent.ACTION_PACKAGE_REPLACED);
        pkgFilter.addDataScheme("package");
        context.registerReceiver(catalogReceiver, pkgFilter, Context.RECEIVER_NOT_EXPORTED);

        IntentFilter cfgFilter = new IntentFilter();
        cfgFilter.addAction(Intent.ACTION_LOCALE_CHANGED);
        cfgFilter.addAction(Intent.ACTION_CONFIGURATION_CHANGED);
        context.registerReceiver(catalogReceiver, cfgFilter, Context.RECEIVER_NOT_EXPORTED);
        receiversRegistered = true;

        readerThread = new Thread(this::readerLoop, "DroidloomWidgetDoorbell");
        readerThread.setDaemon(true);
        readerThread.start();
    }

    public void close() {
        closed = true;
        if (receiversRegistered) {
            receiversRegistered = false;
            try { context.unregisterReceiver(unlockReceiver); } catch (Exception ignored) {}
            try { context.unregisterReceiver(catalogReceiver); } catch (Exception ignored) {}
        }
        HostChannel ch = activeChannel;
        activeChannel = null;
        if (ch != null) {
            try { ch.close(); } catch (IOException ignored) {}
        }
        if (controlHandler != null) {
            controlHandler.post(() -> {
                unbindWidgetServiceLocked();
                clearCachedState();
            });
        }
        if (controlThread != null) {
            controlThread.quitSafely();
        }
    }

    public void dump(PrintWriter out) {
        synchronized (lock) {
            out.println("widgets: connected=" + (activeChannel != null)
                    + " unlocked=" + userUnlocked
                    + " hostBound=" + (serviceMessenger != null)
                    + " cached=" + cachedInstances.size());
        }
    }

    private void readerLoop() {
        byte[] buffer = new byte[MAX_PACKET];
        long backoffMs = 500L;
        while (!closed) {
            HostChannel channel = null;
            try {
                channel = HostChannel.open(HostChannel.WIDGETS);
                activeChannel = channel;
                controlHandler.post(this::onHostConnected);

                while (!closed) {
                    WidgetsNative.Packet packet = WidgetsNative.recvPacket(
                            channel.getFileDescriptor(), buffer);
                    if (packet == null) break;
                    backoffMs = 500L; // The host talks: a later close is a new start.
                    String json = new String(packet.payload, 0, packet.length, StandardCharsets.UTF_8);
                    ParcelFileDescriptor fd = packet.fd;
                    controlHandler.post(() -> handleIncomingPacket(json, fd));
                }
            } catch (IOException error) {
                if (!closed) {
                    Log.i(TAG, "Widget host channel closed (" + error.getMessage() + "); retrying");
                }
            } finally {
                if (activeChannel == channel) {
                    activeChannel = null;
                }
                if (channel != null) {
                    try { channel.close(); } catch (IOException ignored) {}
                }
                controlHandler.post(this::onHostDisconnected);
            }
            if (!closed) {
                SystemClock.sleep(backoffMs);
                backoffMs = Math.min(backoffMs * 2L, 2000L);
            }
        }
    }

    private void onHostConnected() {
        clearCachedState();
        sawInstancesDone = false;
        lastInstancesAuthoritative = false;
        if (serviceMessenger != null) {
            try {
                serviceMessenger.send(Message.obtain(null, WidgetHostService.MSG_RESET_SESSION));
            } catch (RemoteException ignored) {
                onWidgetServiceDisconnected();
            }
        }
        if (userUnlocked) {
            scheduleCatalogPublish();
        } else {
            catalogPendingAfterUnlock = true;
        }
    }

    private void onHostDisconnected() {
        clearCachedState();
        sawInstancesDone = false;
        if (serviceMessenger != null) {
            try {
                serviceMessenger.send(Message.obtain(null, WidgetHostService.MSG_RESET_SESSION));
            } catch (RemoteException ignored) {
                onWidgetServiceDisconnected();
            }
        }
        unbindWidgetServiceLocked();
    }

    private void onUserUnlocked() {
        controlHandler.post(() -> {
            if (userUnlocked) return;
            userUnlocked = true;
            if (catalogPendingAfterUnlock && activeChannel != null) {
                catalogPendingAfterUnlock = false;
                scheduleCatalogPublish();
            }
            if (needsWidgetService()) {
                ensureWidgetServiceBound();
            }
        });
    }

    private void handleIncomingPacket(String json, ParcelFileDescriptor fd) {
        boolean fdKept = false;
        try {
            JSONObject obj = new JSONObject(json);
            String type = obj.optString("type", "");
            switch (type) {
                case "hello": {
                    double dps = obj.optDouble("dpi_per_scale", DEFAULT_DPI_PER_SCALE);
                    if (dps > 0.0) dpiPerScale = dps;
                    return;
                }
                case "refresh_catalog": {
                    double dps = obj.optDouble("dpi_per_scale", dpiPerScale);
                    if (dps > 0.0) dpiPerScale = dps;
                    if (userUnlocked) {
                        scheduleCatalogPublish();
                    } else {
                        catalogPendingAfterUnlock = true;
                    }
                    return;
                }
                case "instance": {
                    String id = obj.optString("instance_id", "");
                    if (id.isEmpty()) return;
                    synchronized (lock) {
                        CachedInstance prev = cachedInstances.get(id);
                        if (prev != null) {
                            if (fd != null) {
                                prev.closeFd();
                                prev.factoryFd = fd;
                                fdKept = true;
                            }
                            prev.instanceJson = obj;
                            prev.live = obj.optBoolean("live", false);
                            if (obj.optBoolean("added", false)) {
                                prev.pendingAdded = true;
                            }
                        } else {
                            cachedInstances.put(id, new CachedInstance(id, obj, fd));
                            fdKept = (fd != null);
                        }
                    }
                    boolean shouldStart = obj.optBoolean("live", false)
                            || obj.optBoolean("added", false)
                            || serviceMessenger != null;
                    if (shouldStart && userUnlocked) {
                        if (serviceMessenger != null) {
                            synchronized (lock) {
                                CachedInstance inst = cachedInstances.get(id);
                                if (inst != null) inst.pendingAdded = false;
                            }
                            sendToServiceNow(json, dupFd(getCachedFd(id)));
                        } else {
                            ensureWidgetServiceBound();
                        }
                    }
                    return;
                }
                case "instances_done": {
                    sawInstancesDone = true;
                    lastInstancesAuthoritative = obj.optBoolean("authoritative", false);
                    boolean hasPlaced;
                    synchronized (lock) {
                        hasPlaced = !cachedInstances.isEmpty();
                    }
                    if (!hasPlaced && !WidgetStore.hasStoredBindings(context)) {
                        // Zero placed widgets and empty DE storage: never start :widgets.
                        return;
                    }
                    if (userUnlocked && (serviceMessenger != null || lastInstancesAuthoritative
                            || hasAnyLiveCached())) {
                        forwardPacket(json, null);
                        ensureWidgetServiceBound();
                    }
                    return;
                }
                case "configure": {
                    String id = obj.optString("instance_id", "");
                    synchronized (lock) {
                        CachedInstance inst = cachedInstances.get(id);
                        if (inst != null) inst.lastConfigure = obj;
                    }
                    if (serviceMessenger != null || bindingRequested) {
                        forwardPacket(json, null);
                    }
                    return;
                }
                case "sizes": {
                    String id = obj.optString("instance_id", "");
                    synchronized (lock) {
                        CachedInstance inst = cachedInstances.get(id);
                        if (inst != null) inst.lastSizes = obj;
                    }
                    if (serviceMessenger != null || bindingRequested) {
                        forwardPacket(json, null);
                    }
                    return;
                }
                case "appearance": {
                    String id = obj.optString("instance_id", "");
                    synchronized (lock) {
                        CachedInstance inst = cachedInstances.get(id);
                        if (inst != null) inst.lastAppearance = obj;
                    }
                    if (serviceMessenger != null || bindingRequested) {
                        forwardPacket(json, null);
                    }
                    return;
                }
                case "state": {
                    String id = obj.optString("instance_id", "");
                    boolean live = obj.optBoolean("live", false);
                    synchronized (lock) {
                        CachedInstance inst = cachedInstances.get(id);
                        if (inst != null) inst.live = live;
                    }
                    if (live && userUnlocked) {
                        if (serviceMessenger == null && !bindingRequested) {
                            ensureWidgetServiceBound();
                        } else {
                            forwardPacket(json, null);
                        }
                    } else if (serviceMessenger != null || bindingRequested) {
                        forwardPacket(json, null);
                    }
                    return;
                }
                case "removed": {
                    String id = obj.optString("instance_id", "");
                    synchronized (lock) {
                        CachedInstance removed = cachedInstances.remove(id);
                        if (removed != null) removed.closeFd();
                    }
                    if (userUnlocked && (serviceMessenger != null || bindingRequested
                            || WidgetStore.hasStoredBindings(context))) {
                        forwardPacket(json, null);
                        ensureWidgetServiceBound();
                    }
                    return;
                }
                case "reconfigure":
                case "request_preview": {
                    if (userUnlocked) {
                        forwardPacket(json, null);
                        ensureWidgetServiceBound();
                    }
                    return;
                }
                case "touch":
                case "scroll": {
                    if (serviceMessenger != null) {
                        forwardPacket(json, null);
                    }
                    return;
                }
                default:
                    Log.w(TAG, "Ignoring unknown host widget packet: " + type);
                    break;
            }
        } catch (Exception error) {
            Log.w(TAG, "Invalid widget packet from host", error);
        } finally {
            if (!fdKept && fd != null) {
                try { fd.close(); } catch (IOException ignored) {}
            }
        }
    }

    private void scheduleCatalogPublish() {
        controlHandler.post(() -> {
            if (!userUnlocked || activeChannel == null) return;
            long gen = catalogGeneration.incrementAndGet();
            WidgetCatalog.Snapshot snapshot = WidgetCatalog.collect(context, dpiPerScale);
            try {
                JSONObject begin = new JSONObject();
                begin.put("type", "catalog_begin");
                begin.put("generation", gen);
                begin.put("count", snapshot.widgets.size());
                sendPacket(begin.toString());

                for (Map.Entry<String, String> icon : snapshot.iconsBase64.entrySet()) {
                    JSONObject iconMsg = new JSONObject();
                    iconMsg.put("type", "catalog_icon");
                    iconMsg.put("generation", gen);
                    iconMsg.put("app_id", icon.getKey());
                    iconMsg.put("png_base64", icon.getValue());
                    sendPacket(iconMsg.toString());
                }

                for (int i = 0; i < snapshot.widgets.size(); i++) {
                    JSONObject w = snapshot.widgets.get(i);
                    w.put("type", "catalog_widget");
                    w.put("generation", gen);
                    w.put("index", i);
                    sendPacket(w.toString());
                }

                JSONObject end = new JSONObject();
                end.put("type", "catalog_end");
                end.put("generation", gen);
                sendPacket(end.toString());
            } catch (Exception error) {
                Log.w(TAG, "Failed publishing widget catalog", error);
            }
        });
    }

    private boolean needsWidgetService() {
        synchronized (lock) {
            if (hasAnyLiveCachedLocked()) return true;
            if (!pendingToService.isEmpty()) return true;
            if (sawInstancesDone && lastInstancesAuthoritative
                    && WidgetStore.hasStoredBindings(context)) {
                return true;
            }
        }
        return false;
    }

    private boolean hasAnyLiveCached() {
        synchronized (lock) {
            return hasAnyLiveCachedLocked();
        }
    }

    private boolean hasAnyLiveCachedLocked() {
        for (CachedInstance inst : cachedInstances.values()) {
            if (inst.live) return true;
        }
        return false;
    }

    private ParcelFileDescriptor getCachedFd(String instanceId) {
        synchronized (lock) {
            CachedInstance inst = cachedInstances.get(instanceId);
            return inst == null ? null : inst.factoryFd;
        }
    }

    private void ensureWidgetServiceBound() {
        if (!userUnlocked || closed) return;
        if (serviceMessenger != null || bindingRequested) return;
        Intent intent = new Intent(context, WidgetHostService.class);
        bindingRequested = context.bindService(intent, serviceConnection, Context.BIND_AUTO_CREATE);
        if (!bindingRequested) {
            Log.w(TAG, "Failed binding WidgetHostService (:widgets)");
        }
    }

    private void onWidgetServiceConnected(IBinder binder) {
        serviceMessenger = new Messenger(binder);
        Message attach = Message.obtain(null, WidgetHostService.MSG_ATTACH_CALLBACK);
        attach.replyTo = replyMessenger;
        try {
            serviceMessenger.send(attach);
        } catch (RemoteException error) {
            onWidgetServiceDisconnected();
            return;
        }

        // Replay cached placed widget state (with fresh dup'd factory fds) so a freshly
        // bound :widgets process has every placed widget's current geometry and state.
        List<CachedInstance> snapshot;
        synchronized (lock) {
            snapshot = new ArrayList<>(cachedInstances.values());
        }
        for (CachedInstance inst : snapshot) {
            try {
                JSONObject replay = new JSONObject(inst.instanceJson.toString());
                replay.put("added", inst.pendingAdded);
                replay.put("live", inst.live);
                inst.pendingAdded = false;
                sendToServiceNow(replay.toString(), dupFd(inst.factoryFd));
                if (inst.lastConfigure != null) {
                    sendToServiceNow(inst.lastConfigure.toString(), null);
                }
                if (inst.lastSizes != null) {
                    sendToServiceNow(inst.lastSizes.toString(), null);
                }
                if (inst.lastAppearance != null) {
                    sendToServiceNow(inst.lastAppearance.toString(), null);
                }
            } catch (Exception error) {
                Log.w(TAG, "Failed replaying cached widget " + inst.instanceId, error);
            }
        }
        if (sawInstancesDone) {
            try {
                JSONObject done = new JSONObject();
                done.put("type", "instances_done");
                done.put("authoritative", lastInstancesAuthoritative);
                sendToServiceNow(done.toString(), null);
            } catch (Exception ignored) {
            }
        }

        // Flush any queued one-shot requests (request_preview, reconfigure, removed, etc.).
        while (!pendingToService.isEmpty()) {
            QueuedPacket pkt = pendingToService.poll();
            if (pkt == null) break;
            // Skip duplicate instance packets already replayed above.
            try {
                String type = new JSONObject(pkt.json).optString("type", "");
                if ("instance".equals(type) || "instances_done".equals(type)) {
                    pkt.closeFd();
                    continue;
                }
            } catch (Exception ignored) {
            }
            sendToServiceNow(pkt.json, pkt.fd);
        }
    }

    private void onWidgetServiceDisconnected() {
        serviceMessenger = null;
        bindingRequested = false;
    }

    private void handleIdleUnbind() {
        if (hasAnyLiveCached() || !pendingToService.isEmpty()) {
            return;
        }
        Log.i(TAG, "Unbinding idle :widgets host service");
        unbindWidgetServiceLocked();
    }

    private void unbindWidgetServiceLocked() {
        if (bindingRequested || serviceMessenger != null) {
            try {
                context.unbindService(serviceConnection);
            } catch (Exception ignored) {
            }
            bindingRequested = false;
            serviceMessenger = null;
        }
    }

    private void forwardPacket(String json, ParcelFileDescriptor fd) {
        if (serviceMessenger != null) {
            sendToServiceNow(json, fd);
        } else {
            while (pendingToService.size() >= 128) {
                QueuedPacket dropped = pendingToService.poll();
                if (dropped != null) dropped.closeFd();
            }
            pendingToService.add(new QueuedPacket(json, fd));
        }
    }

    private void sendToServiceNow(String json, ParcelFileDescriptor fd) {
        Messenger target = serviceMessenger;
        if (target == null) {
            if (fd != null) {
                try { fd.close(); } catch (IOException ignored) {}
            }
            return;
        }
        Message msg = Message.obtain(null, WidgetHostService.MSG_HOST_PACKET);
        Bundle b = new Bundle();
        b.putString(WidgetHostService.KEY_JSON, json);
        if (fd != null) b.putParcelable(WidgetHostService.KEY_FD, fd);
        msg.setData(b);
        try {
            target.send(msg);
        } catch (RemoteException error) {
            Log.w(TAG, "Sending packet to :widgets failed", error);
            onWidgetServiceDisconnected();
        } finally {
            if (fd != null) {
                try { fd.close(); } catch (IOException ignored) {}
            }
        }
    }

    private void sendPacket(String json) {
        HostChannel ch = activeChannel;
        if (ch == null) return;
        byte[] bytes = json.getBytes(StandardCharsets.UTF_8);
        try {
            WidgetsNative.sendPacket(ch.getFileDescriptor(), bytes, bytes.length);
        } catch (IOException error) {
            Log.w(TAG, "Widget host channel write failed: " + error.getMessage());
            ch.shutdownInput();
        }
    }

    private void clearCachedState() {
        synchronized (lock) {
            for (CachedInstance inst : cachedInstances.values()) {
                inst.closeFd();
            }
            cachedInstances.clear();
        }
        while (!pendingToService.isEmpty()) {
            QueuedPacket pkt = pendingToService.poll();
            if (pkt != null) pkt.closeFd();
        }
    }

    private static ParcelFileDescriptor dupFd(ParcelFileDescriptor fd) {
        if (fd == null) return null;
        try {
            return ParcelFileDescriptor.dup(fd.getFileDescriptor());
        } catch (IOException error) {
            Log.w(TAG, "dupFd failed", error);
            return null;
        }
    }
}
