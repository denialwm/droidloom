/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui.widgets;

import android.content.Context;
import android.util.Log;
import java.io.File;
import java.io.FileOutputStream;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.Iterator;
import java.util.List;
import java.util.Map;
import java.util.Set;
import org.json.JSONArray;
import org.json.JSONObject;

/**
 * Device-encrypted mapping between Denial widget instance_ids (UUIDs) and Android appWidgetIds.
 * Supports tombstoned orphan garbage collection on authoritative host syncs.
 */
final class WidgetStore {
    private static final String TAG = "DroidloomWidgets";
    private static final String FILE_NAME = "widget_bindings_v1.json";
    private static final int ORPHAN_SESSIONS_THRESHOLD = 2;
    private static final long ORPHAN_AGE_THRESHOLD_MS = 7L * 24L * 60L * 60L * 1000L;

    static final class Binding {
        final String instanceId;
        int appWidgetId;
        String kind;
        boolean configured;
        int missingSessions;
        long missingSinceMs;

        Binding(String instanceId, int appWidgetId, String kind, boolean configured,
                int missingSessions, long missingSinceMs) {
            this.instanceId = instanceId;
            this.appWidgetId = appWidgetId;
            this.kind = kind;
            this.configured = configured;
            this.missingSessions = missingSessions;
            this.missingSinceMs = missingSinceMs;
        }
    }

    private final File file;
    private final Map<String, Binding> bindings = new HashMap<>();

    WidgetStore(Context context) {
        Context de = context.createDeviceProtectedStorageContext();
        this.file = new File(de.getFilesDir(), FILE_NAME);
        load();
    }

    /** Cheap check safe to call from SystemUIService without starting :widgets. */
    static boolean hasStoredBindings(Context context) {
        Context de = context.createDeviceProtectedStorageContext();
        File f = new File(de.getFilesDir(), FILE_NAME);
        if (!f.isFile() || f.length() == 0) return false;
        try {
            String raw = new String(Files.readAllBytes(f.toPath()), StandardCharsets.UTF_8);
            JSONObject root = new JSONObject(raw);
            JSONArray arr = root.optJSONArray("bindings");
            return arr != null && arr.length() > 0;
        } catch (Exception ignored) {
            // Treat unreadable file conservatively as non-empty so :widgets can inspect it.
            return true;
        }
    }

    synchronized Binding get(String instanceId) {
        return bindings.get(instanceId);
    }

    synchronized void put(Binding binding) {
        bindings.put(binding.instanceId, binding);
        save();
    }

    synchronized Binding remove(String instanceId) {
        Binding removed = bindings.remove(instanceId);
        if (removed != null) save();
        return removed;
    }

    synchronized boolean isEmpty() {
        return bindings.isEmpty();
    }

    /**
     * Reconciles stored bindings against an authoritative set of placed instance_ids.
     * Clears tombstones for present bindings, tombstones newly missing bindings, and
     * removes bindings missing across at least 2 authoritative sessions or 7 days.
     */
    synchronized List<Binding> reconcileAuthoritative(Set<String> activeInstanceIds, long nowMs) {
        List<Binding> expired = new ArrayList<>();
        boolean dirty = false;
        Iterator<Map.Entry<String, Binding>> it = bindings.entrySet().iterator();
        while (it.hasNext()) {
            Binding b = it.next().getValue();
            if (activeInstanceIds.contains(b.instanceId)) {
                if (b.missingSessions != 0 || b.missingSinceMs != 0L) {
                    b.missingSessions = 0;
                    b.missingSinceMs = 0L;
                    dirty = true;
                }
            } else {
                b.missingSessions++;
                if (b.missingSinceMs <= 0L) {
                    b.missingSinceMs = nowMs;
                }
                dirty = true;
                if (b.missingSessions >= ORPHAN_SESSIONS_THRESHOLD
                        || (nowMs - b.missingSinceMs) >= ORPHAN_AGE_THRESHOLD_MS) {
                    expired.add(b);
                    it.remove();
                }
            }
        }
        if (dirty) save();
        return expired;
    }

    private void load() {
        bindings.clear();
        if (!file.isFile()) return;
        try {
            String raw = new String(Files.readAllBytes(file.toPath()), StandardCharsets.UTF_8);
            JSONObject root = new JSONObject(raw);
            JSONArray arr = root.optJSONArray("bindings");
            if (arr == null) return;
            for (int i = 0; i < arr.length(); i++) {
                JSONObject item = arr.optJSONObject(i);
                if (item == null) continue;
                String instanceId = item.optString("instance_id", "");
                int appWidgetId = item.optInt("app_widget_id", -1);
                String kind = item.optString("kind", "");
                if (instanceId.isEmpty() || appWidgetId < 0 || kind.isEmpty()) continue;
                bindings.put(instanceId, new Binding(
                        instanceId,
                        appWidgetId,
                        kind,
                        item.optBoolean("configured", true),
                        item.optInt("missing_sessions", 0),
                        item.optLong("missing_since_ms", 0L)));
            }
        } catch (Exception error) {
            Log.w(TAG, "Failed to read widget bindings store", error);
        }
    }

    private void save() {
        File parent = file.getParentFile();
        if (parent != null && !parent.exists()) {
            parent.mkdirs();
        }
        File tmp = new File(file.getParentFile(), FILE_NAME + ".tmp");
        try {
            JSONObject root = new JSONObject();
            root.put("version", 1);
            JSONArray arr = new JSONArray();
            for (Binding b : bindings.values()) {
                JSONObject item = new JSONObject();
                item.put("instance_id", b.instanceId);
                item.put("app_widget_id", b.appWidgetId);
                item.put("kind", b.kind);
                item.put("configured", b.configured);
                item.put("missing_sessions", b.missingSessions);
                item.put("missing_since_ms", b.missingSinceMs);
                arr.put(item);
            }
            root.put("bindings", arr);
            byte[] bytes = root.toString().getBytes(StandardCharsets.UTF_8);
            try (FileOutputStream out = new FileOutputStream(tmp)) {
                out.write(bytes);
                out.getFD().sync();
            }
            if (!tmp.renameTo(file)) {
                throw new IOException("renameTo failed");
            }
        } catch (Exception error) {
            Log.w(TAG, "Failed to save widget bindings store", error);
            tmp.delete();
        }
    }
}
