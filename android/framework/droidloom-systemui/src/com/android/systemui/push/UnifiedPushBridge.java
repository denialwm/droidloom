/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui.push;

import android.app.PendingIntent;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.SharedPreferences;
import android.content.pm.ApplicationInfo;
import android.content.pm.PackageManager;
import android.net.Uri;
import android.util.Log;
import com.android.droidloom.runtime.HostChannel;
import java.io.DataInputStream;
import java.io.DataOutputStream;
import java.io.PrintWriter;
import java.nio.charset.StandardCharsets;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import org.json.JSONObject;

/**
 * Bridges Android UnifiedPush distributor intents over HostChannel.PUSH to the
 * host session's UnifiedPush v2 distributor (for example, phonewave-pushd).
 */
public final class UnifiedPushBridge implements AutoCloseable {
    private static final String TAG = "DroidloomUnifiedPush";
    private static final int ABI = 1;
    private static final int MAX_FRAME = 65536;
    private static final int MAX_OUTBOUND = 128;
    private static final int MAX_TOKEN_BYTES = 100;

    static final String ACTION_REGISTER = "org.unifiedpush.android.distributor.REGISTER";
    static final String ACTION_UNREGISTER = "org.unifiedpush.android.distributor.UNREGISTER";
    static final String ACTION_MESSAGE_ACK = "org.unifiedpush.android.distributor.MESSAGE_ACK";

    private static final String CONNECTOR_NEW_ENDPOINT =
            "org.unifiedpush.android.connector.NEW_ENDPOINT";
    private static final String CONNECTOR_MESSAGE =
            "org.unifiedpush.android.connector.MESSAGE";
    private static final String CONNECTOR_UNREGISTERED =
            "org.unifiedpush.android.connector.UNREGISTERED";
    private static final String CONNECTOR_REGISTRATION_FAILED =
            "org.unifiedpush.android.connector.REGISTRATION_FAILED";

    private static volatile UnifiedPushBridge instance;

    private final Context context;
    private final SharedPreferences prefs;
    private final Object lock = new Object();
    private final Map<String, String> tokenToPackage = new HashMap<>();
    private final ArrayDeque<JSONObject> outbound = new ArrayDeque<>();
    private volatile boolean stopped;
    private volatile boolean connected;
    private volatile HostChannel socket;

    private final BroadcastReceiver packageRemoved = new BroadcastReceiver() {
        @Override public void onReceive(Context ctx, Intent intent) {
            if (intent == null || intent.getBooleanExtra(Intent.EXTRA_REPLACING, false)) return;
            Uri data = intent.getData();
            if (data == null) return;
            String pkg = data.getSchemeSpecificPart();
            if (pkg != null && !pkg.isEmpty()) unregisterPackage(pkg);
        }
    };

    public UnifiedPushBridge(Context context) {
        this.context = context;
        this.prefs = context.createDeviceProtectedStorageContext()
                .getSharedPreferences("droidloom_unifiedpush", Context.MODE_PRIVATE);
        for (Map.Entry<String, ?> entry : prefs.getAll().entrySet()) {
            if (entry.getValue() instanceof String pkg && !pkg.isEmpty()) {
                tokenToPackage.put(entry.getKey(), pkg);
            }
        }
    }

    static UnifiedPushBridge active() {
        return instance;
    }

    public void start() {
        instance = this;
        IntentFilter filter = new IntentFilter(Intent.ACTION_PACKAGE_REMOVED);
        filter.addDataScheme("package");
        context.registerReceiver(packageRemoved, filter);
        Log.i(TAG, "DROIDLOOM_PUSH_ABI=" + ABI + ";");
        Thread worker = new Thread(this::connectLoop, "droidloom-push");
        worker.setDaemon(true);
        worker.start();
    }

    @Override public void close() {
        stopped = true;
        if (instance == this) instance = null;
        try { context.unregisterReceiver(packageRemoved); } catch (Exception ignored) { }
        disconnect();
    }

    public void dump(PrintWriter out) {
        int regs;
        synchronized (lock) { regs = tokenToPackage.size(); }
        out.println("unifiedPushConnected=" + connected + " registrations=" + regs);
    }

    void handleIntent(Intent intent) {
        if (intent == null) return;
        String action = intent.getAction();
        if (action == null) return;
        switch (action) {
            case ACTION_REGISTER -> handleRegister(intent);
            case ACTION_UNREGISTER -> handleUnregister(intent);
            case ACTION_MESSAGE_ACK -> { /* Host acks Autopush upon delivery confirmation. */ }
            default -> { }
        }
    }

    private void handleRegister(Intent intent) {
        String token = intent.getStringExtra("token");
        if (token == null || token.isEmpty() || token.length() > MAX_TOKEN_BYTES) return;

        PendingIntent pi = intent.getParcelableExtra("pi", PendingIntent.class);
        String pkg = pi != null ? pi.getCreatorPackage() : intent.getStringExtra("application");
        if (pkg == null || pkg.isEmpty()) return;

        String appLabel = resolveAppLabel(pkg);
        if (appLabel == null) return;

        synchronized (lock) {
            String owner = tokenToPackage.get(token);
            if (owner != null && !owner.equals(pkg)) {
                sendRegistrationFailed(pkg, token, "UNAUTHORIZED");
                return;
            }
            tokenToPackage.put(token, pkg);
            prefs.edit().putString(token, pkg).apply();
        }

        String appMessage = intent.getStringExtra("message");
        String description = (appMessage != null && !appMessage.trim().isEmpty())
                ? appLabel + " (" + appMessage.trim() + ")"
                : appLabel + " (Android)";
        String vapid = intent.getStringExtra("vapid");

        try {
            JSONObject frame = new JSONObject()
                    .put("type", "register")
                    .put("token", token)
                    .put("description", description);
            if (vapid != null && !vapid.trim().isEmpty()) {
                frame.put("vapid", vapid.trim());
            }
            enqueue(frame);
        } catch (Exception error) {
            Log.w(TAG, "Failed to encode register frame: " + error.getClass().getSimpleName());
        }
    }

    private void handleUnregister(Intent intent) {
        String token = intent.getStringExtra("token");
        if (token == null || token.isEmpty()) return;

        PendingIntent pi = intent.getParcelableExtra("pi", PendingIntent.class);
        String callerPkg = pi != null ? pi.getCreatorPackage() : intent.getStringExtra("application");
        // Only the package that registered a token may end it.
        if (callerPkg == null || callerPkg.isEmpty()) return;
        synchronized (lock) {
            String owner = tokenToPackage.get(token);
            if (owner == null || !owner.equals(callerPkg)) return;
            tokenToPackage.remove(token);
            prefs.edit().remove(token).apply();
        }

        try {
            enqueue(new JSONObject().put("type", "unregister").put("token", token));
        } catch (Exception error) {
            Log.w(TAG, "Failed to encode unregister frame: " + error.getClass().getSimpleName());
        }
    }

    private void unregisterPackage(String pkg) {
        List<String> tokens = new ArrayList<>();
        synchronized (lock) {
            SharedPreferences.Editor editor = prefs.edit();
            for (Map.Entry<String, String> entry : tokenToPackage.entrySet()) {
                if (pkg.equals(entry.getValue())) {
                    tokens.add(entry.getKey());
                    editor.remove(entry.getKey());
                }
            }
            for (String token : tokens) tokenToPackage.remove(token);
            if (!tokens.isEmpty()) editor.apply();
        }
        for (String token : tokens) {
            try {
                enqueue(new JSONObject().put("type", "unregister").put("token", token));
            } catch (Exception ignored) { }
        }
    }

    private String resolveAppLabel(String pkg) {
        try {
            PackageManager pm = context.getPackageManager();
            ApplicationInfo info = pm.getApplicationInfo(pkg, 0);
            CharSequence label = pm.getApplicationLabel(info);
            return label != null && label.length() > 0 ? label.toString() : pkg;
        } catch (PackageManager.NameNotFoundException ignored) {
            return null;
        }
    }

    private void enqueue(JSONObject frame) {
        synchronized (lock) {
            while (outbound.size() >= MAX_OUTBOUND) outbound.pollFirst();
            outbound.addLast(frame);
            lock.notifyAll();
        }
    }

    private void connectLoop() {
        com.android.droidloom.runtime.CpuPlacement.background();
        while (!stopped) {
            try (HostChannel current = HostChannel.open(HostChannel.PUSH)) {
                socket = current;
                DataOutputStream out = new DataOutputStream(current.getOutputStream());
                sendFrame(out, new JSONObject().put("type", "hello").put("abi", ABI));
                current.setSoTimeout(5000);
                DataInputStream in = new DataInputStream(current.getInputStream());
                JSONObject hello = readFrame(in);
                if (!"hello".equals(hello.optString("type")) || hello.optInt("abi") != ABI) {
                    throw new IllegalArgumentException("Unexpected host push ABI");
                }
                current.setSoTimeout(0);
                connected = true;
                Thread writer = new Thread(() -> writeLoop(current, out), "droidloom-push-out");
                writer.setDaemon(true);
                writer.start();
                readLoop(in);
            } catch (Exception error) {
                if (!stopped) {
                    Log.d(TAG, "Push host channel disconnected: " + error.getClass().getSimpleName());
                }
            } finally {
                disconnect();
            }
            if (!stopped) {
                try { Thread.sleep(2000); } catch (InterruptedException ignored) { }
            }
        }
    }

    private void writeLoop(HostChannel current, DataOutputStream out) {
        try {
            while (!stopped && socket == current) {
                JSONObject next;
                synchronized (lock) {
                    while (!stopped && socket == current && outbound.isEmpty()) {
                        lock.wait(1000);
                    }
                    if (stopped || socket != current) return;
                    next = outbound.pollFirst();
                }
                if (next != null) sendFrame(out, next);
            }
        } catch (Exception ignored) {
            closeSocket(current);
        }
    }

    private void readLoop(DataInputStream in) throws Exception {
        while (!stopped) {
            JSONObject frame = readFrame(in);
            String type = frame.optString("type");
            String token = frame.optString("token");
            if (token.isEmpty()) continue;

            String pkg;
            synchronized (lock) {
                pkg = tokenToPackage.get(token);
                if ("unregistered".equals(type) && pkg != null) {
                    tokenToPackage.remove(token);
                    prefs.edit().remove(token).apply();
                }
            }
            if (pkg == null) continue;

            switch (type) {
                case "new_endpoint" -> {
                    String endpoint = frame.optString("endpoint");
                    if (!endpoint.isEmpty()) sendNewEndpoint(pkg, token, endpoint);
                }
                case "register_failed" -> {
                    String reason = frame.optString("reason", "INTERNAL_ERROR");
                    sendRegistrationFailed(pkg, token, reason);
                }
                case "message" -> {
                    byte[] payload = decodeHex(frame.optString("payload_hex"));
                    String id = frame.optString("id");
                    sendMessage(pkg, token, payload, id);
                }
                case "unregistered" -> sendUnregistered(pkg, token);
                default -> { }
            }
        }
    }

    private void sendNewEndpoint(String pkg, String token, String endpoint) {
        Intent intent = new Intent(CONNECTOR_NEW_ENDPOINT)
                .setPackage(pkg)
                .putExtra("token", token)
                .putExtra("endpoint", endpoint);
        context.sendBroadcast(intent);
    }

    private void sendMessage(String pkg, String token, byte[] payload, String id) {
        Intent intent = new Intent(CONNECTOR_MESSAGE)
                .setPackage(pkg)
                .putExtra("token", token)
                .putExtra("bytesMessage", payload);
        if (id != null && !id.isEmpty()) {
            intent.putExtra("id", id);
        }
        context.sendBroadcast(intent);
    }

    private void sendUnregistered(String pkg, String token) {
        Intent intent = new Intent(CONNECTOR_UNREGISTERED)
                .setPackage(pkg)
                .putExtra("token", token);
        context.sendBroadcast(intent);
    }

    private void sendRegistrationFailed(String pkg, String token, String reason) {
        Intent intent = new Intent(CONNECTOR_REGISTRATION_FAILED)
                .setPackage(pkg)
                .putExtra("token", token)
                .putExtra("reason", reason);
        context.sendBroadcast(intent);
    }

    private static void sendFrame(DataOutputStream out, JSONObject frame) throws Exception {
        byte[] bytes = frame.toString().getBytes(StandardCharsets.UTF_8);
        if (bytes.length > MAX_FRAME) throw new IllegalArgumentException("Frame too large");
        out.writeInt(bytes.length);
        out.write(bytes);
        out.flush();
    }

    private static JSONObject readFrame(DataInputStream in) throws Exception {
        int len = in.readInt();
        if (len <= 0 || len > MAX_FRAME) throw new IllegalArgumentException("Invalid frame length");
        byte[] bytes = new byte[len];
        in.readFully(bytes);
        return new JSONObject(new String(bytes, StandardCharsets.UTF_8));
    }

    private static byte[] decodeHex(String hex) {
        if (hex == null || hex.isEmpty() || (hex.length() & 1) != 0) return new byte[0];
        byte[] out = new byte[hex.length() / 2];
        for (int i = 0; i < out.length; i++) {
            int hi = Character.digit(hex.charAt(i * 2), 16);
            int lo = Character.digit(hex.charAt(i * 2 + 1), 16);
            if (hi < 0 || lo < 0) return new byte[0];
            out[i] = (byte) ((hi << 4) | lo);
        }
        return out;
    }

    private static void closeSocket(HostChannel current) {
        try { current.close(); } catch (Exception ignored) { }
    }

    private void disconnect() {
        connected = false;
        HostChannel current = socket;
        socket = null;
        if (current != null) closeSocket(current);
        synchronized (lock) { lock.notifyAll(); }
    }
}
