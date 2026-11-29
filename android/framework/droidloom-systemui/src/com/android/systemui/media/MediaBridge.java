/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui.media;

import android.app.ActivityOptions;
import android.app.PendingIntent;
import android.content.Context;
import android.content.Intent;
import android.graphics.Bitmap;
import android.media.MediaMetadata;
import android.media.session.MediaController;
import android.media.session.MediaSession;
import android.media.session.MediaSessionManager;
import android.media.session.PlaybackState;
import android.os.Handler;
import android.os.SystemClock;
import android.os.UserHandle;
import android.util.Log;
import com.android.droidloom.runtime.HostChannel;
import java.io.ByteArrayOutputStream;
import java.io.DataInputStream;
import java.io.DataOutputStream;
import java.io.PrintWriter;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Set;
import org.json.JSONObject;

/**
 * Android's active media sessions as host players: the presenter turns each
 * one into an MPRIS player. Session callbacks only mark a player changed; a
 * worker reads its state and sends it, so the main thread never encodes.
 * Commands come back by player ID and run through the session's transport
 * controls; session objects never cross the socket.
 */
public final class MediaBridge implements AutoCloseable {
    private static final String TAG = "DroidloomMedia";
    private static final int ABI = 1;
    private static final int MAX_PLAYERS = 16;
    private static final int MAX_FRAME = 1 << 20;
    private static final int ART_SIZE = 512;
    // Bits of the record's "actions".
    private static final int PLAY = 1, PAUSE = 2, NEXT = 4, PREVIOUS = 8, SEEK = 16, STOP = 32,
            RAISE = 64;
    private final Context context;
    private final Handler main;
    private final MediaSessionManager sessions;
    private final Object lock = new Object();
    // Guarded by lock; the main thread adds and removes, the writer reads.
    private final LinkedHashMap<Integer, Player> players = new LinkedHashMap<>();
    // Main thread only.
    private final HashMap<MediaSession.Token, Player> byToken = new HashMap<>();
    private final MediaSessionManager.OnActiveSessionsChangedListener listener =
            controllers -> sync(controllers);
    private int nextId;
    private boolean dirty;
    private volatile boolean stopped, connected;
    private volatile HostChannel socket;
    // The sessions the host holds as players; replaced whole, never changed.
    private volatile Set<MediaSession.Token> published = Set.of();
    private volatile Runnable onPublished;

    private final class Player extends MediaController.Callback {
        final int id;
        final MediaController controller;
        // Guarded by lock: bumped on any change, and on metadata changes.
        long version, metadata;
        Player(int id, MediaController controller) { this.id = id; this.controller = controller; }
        @Override public void onPlaybackStateChanged(PlaybackState state) { changed(false); }
        @Override public void onMetadataChanged(MediaMetadata data) { changed(true); }
        @Override public void onSessionDestroyed() { main.post(() -> drop(controller.getSessionToken())); }
        void changed(boolean art) {
            synchronized (lock) { version++; if (art) metadata++; dirty = true; lock.notifyAll(); }
        }
    }

    public MediaBridge(Context context) {
        this.context = context;
        main = new Handler(context.getMainLooper());
        sessions = context.getSystemService(MediaSessionManager.class);
    }

    public void start() {
        try {
            // SystemUI holds MEDIA_CONTENT_CONTROL, so no listener component is needed.
            sessions.addOnActiveSessionsChangedListener(listener, null, main);
            sync(sessions.getActiveSessions(null));
            Log.i(TAG, "DROIDLOOM_MEDIA_ABI=" + ABI + ";");
            Thread worker = new Thread(this::connect, "droidloom-media");
            worker.setDaemon(true);
            worker.start();
        } catch (Exception e) {
            Log.e(TAG, "Media session listener registration failed: " + e.getClass().getSimpleName());
        }
    }

    /** Runs, on any thread, when the sessions the host holds change. */
    public void setOnPublished(Runnable listener) { onPublished = listener; }

    /** The host holds [token]'s session as a player, with its own controls. */
    public boolean publishes(MediaSession.Token token) {
        return token != null && published.contains(token);
    }

    private void publish(Set<MediaSession.Token> tokens) {
        if (tokens.equals(published)) return;
        published = tokens;
        Runnable listener = onPublished;
        if (listener != null) listener.run();
    }

    /** Main thread: follows the active session list. */
    private void sync(List<MediaController> controllers) {
        HashSet<MediaSession.Token> live = new HashSet<>();
        if (controllers != null) for (MediaController controller : controllers) {
            MediaSession.Token token = controller.getSessionToken();
            live.add(token);
            if (byToken.containsKey(token) || byToken.size() >= MAX_PLAYERS) continue;
            Player player = new Player(++nextId, controller);
            byToken.put(token, player);
            synchronized (lock) { players.put(player.id, player); dirty = true; lock.notifyAll(); }
            controller.registerCallback(player, main);
        }
        for (MediaSession.Token token : new ArrayList<>(byToken.keySet()))
            if (!live.contains(token)) drop(token);
    }

    private void drop(MediaSession.Token token) {
        Player player = byToken.remove(token);
        if (player == null) return;
        player.controller.unregisterCallback(player);
        synchronized (lock) { players.remove(player.id); dirty = true; lock.notifyAll(); }
    }

    private void connect() {
        com.android.droidloom.runtime.CpuPlacement.background();
        while (!stopped) {
            try (HostChannel current = HostChannel.open(HostChannel.MEDIA)) {
                socket = current;
                DataOutputStream out = new DataOutputStream(current.getOutputStream());
                send(out, new JSONObject().put("type", "hello").put("abi", ABI));
                current.setSoTimeout(5000);
                DataInputStream input = new DataInputStream(current.getInputStream());
                JSONObject hello = read(input);
                if (!"hello".equals(hello.optString("type")) || hello.optInt("abi") != ABI)
                    throw new IllegalArgumentException();
                current.setSoTimeout(0);
                connected = true;
                Thread writer = new Thread(() -> write(current, out), "droidloom-media-out");
                writer.setDaemon(true);
                writer.start();
                try {
                    while (!stopped) {
                        JSONObject message = read(input);
                        main.post(() -> command(message));
                    }
                } finally {
                    connected = false;
                    closeSocket(current);
                    synchronized (lock) { lock.notifyAll(); }
                    writer.join();
                }
            } catch (Exception e) {
                if (!stopped) Log.w(TAG, "Media transport disconnected: " + e.getClass().getSimpleName());
            } finally { connected = false; socket = null; }
            if (!stopped) try { Thread.sleep(2000); } catch (InterruptedException ignored) { }
        }
    }

    /** Sends each changed player whole, its artwork only when the metadata changed. */
    private void write(HostChannel current, DataOutputStream out) {
        com.android.droidloom.runtime.CpuPlacement.background();
        // Per sent player: the version and metadata version the host has.
        HashMap<Integer, long[]> sent = new HashMap<>();
        boolean first = true;
        try {
            while (!stopped && connected) {
                ArrayList<Player> list;
                HashMap<Integer, long[]> versions = new HashMap<>();
                synchronized (lock) {
                    while (!stopped && connected && !dirty && !first) lock.wait();
                    if (stopped || !connected) return;
                    dirty = false;
                    list = new ArrayList<>(players.values());
                    for (Player p : list) versions.put(p.id, new long[] {p.version, p.metadata});
                }
                first = false;
                HashSet<Integer> shown = new HashSet<>();
                for (Player player : list) {
                    long[] now = versions.get(player.id), had = sent.get(player.id);
                    PlaybackState state = player.controller.getPlaybackState();
                    MediaMetadata data = player.controller.getMetadata();
                    if (!shown(state, data)) continue;
                    shown.add(player.id);
                    if (had != null && had[0] == now[0]) continue;
                    boolean art = had == null || had[1] != now[1];
                    send(out, new JSONObject().put("type", "player")
                            .put("player", encode(player, state, data, art)));
                    sent.put(player.id, now);
                }
                for (Integer id : new ArrayList<>(sent.keySet())) if (!shown.contains(id)) {
                    send(out, new JSONObject().put("type", "remove").put("id", id));
                    sent.remove(id);
                }
                HashSet<MediaSession.Token> tokens = new HashSet<>();
                for (Player player : list) if (sent.containsKey(player.id))
                    tokens.add(player.controller.getSessionToken());
                publish(Set.copyOf(tokens));
            }
        } catch (Exception e) { closeSocket(current); }
        finally { publish(Set.of()); }
    }

    /** A session that never played and names nothing is not a player yet. */
    private static boolean shown(PlaybackState state, MediaMetadata data) {
        boolean titled = data != null && !title(data).isEmpty();
        return titled || (state != null && state.getState() != PlaybackState.STATE_NONE);
    }

    private JSONObject encode(Player player, PlaybackState state, MediaMetadata data, boolean art)
            throws Exception {
        MediaController c = player.controller;
        String pkg = c.getPackageName();
        int status = 0;
        long position = 0;
        double rate = 0;
        long actions = 0;
        if (state != null) {
            switch (state.getState()) {
                case PlaybackState.STATE_PAUSED: status = 1; break;
                case PlaybackState.STATE_PLAYING: case PlaybackState.STATE_BUFFERING:
                case PlaybackState.STATE_CONNECTING: case PlaybackState.STATE_FAST_FORWARDING:
                case PlaybackState.STATE_REWINDING: case PlaybackState.STATE_SKIPPING_TO_NEXT:
                case PlaybackState.STATE_SKIPPING_TO_PREVIOUS:
                case PlaybackState.STATE_SKIPPING_TO_QUEUE_ITEM: status = 2; break;
                default: status = 0;
            }
            position = state.getPosition();
            // Only a playing session's position moves; buffering holds it.
            if (state.getState() == PlaybackState.STATE_PLAYING) {
                rate = state.getPlaybackSpeed();
                long since = state.getLastPositionUpdateTime();
                if (since > 0) position += (long) ((SystemClock.elapsedRealtime() - since) * rate);
            }
            actions = state.getActions();
        }
        long duration = data == null ? 0 : Math.max(0, data.getLong(MediaMetadata.METADATA_KEY_DURATION));
        position = Math.max(0, duration > 0 ? Math.min(position, duration) : position);
        int bits = 0;
        if ((actions & (PlaybackState.ACTION_PLAY | PlaybackState.ACTION_PLAY_PAUSE)) != 0) bits |= PLAY;
        if ((actions & (PlaybackState.ACTION_PAUSE | PlaybackState.ACTION_PLAY_PAUSE)) != 0) bits |= PAUSE;
        if ((actions & PlaybackState.ACTION_SKIP_TO_NEXT) != 0) bits |= NEXT;
        if ((actions & PlaybackState.ACTION_SKIP_TO_PREVIOUS) != 0) bits |= PREVIOUS;
        if ((actions & PlaybackState.ACTION_SEEK_TO) != 0 && duration > 0) bits |= SEEK;
        if ((actions & PlaybackState.ACTION_STOP) != 0) bits |= STOP;
        String component = component(pkg);
        if (c.getSessionActivity() != null || !component.isEmpty()) bits |= RAISE;
        String label = pkg;
        try {
            label = context.getPackageManager().getApplicationLabel(
                    context.getPackageManager().getApplicationInfo(pkg, 0)).toString();
        } catch (android.content.pm.PackageManager.NameNotFoundException ignored) { }
        JSONObject out = new JSONObject().put("id", player.id).put("package", pkg)
                .put("app", text(label, 256)).put("component", component)
                .put("user", UserHandle.myUserId())
                .put("status", status).put("position", position).put("duration", duration)
                .put("rate", rate).put("actions", bits)
                .put("title", data == null ? "" : title(data))
                .put("artist", data == null ? "" : artist(data))
                .put("album", data == null ? "" : string(data, MediaMetadata.METADATA_KEY_ALBUM))
                .put("album_artist", data == null ? "" : string(data, MediaMetadata.METADATA_KEY_ALBUM_ARTIST))
                .put("media_id", data == null ? "" : string(data, MediaMetadata.METADATA_KEY_MEDIA_ID));
        if (art) out.put("art", art(data));
        return out;
    }

    private static String title(MediaMetadata data) {
        String title = string(data, MediaMetadata.METADATA_KEY_TITLE);
        return title.isEmpty() ? string(data, MediaMetadata.METADATA_KEY_DISPLAY_TITLE) : title;
    }
    private static String artist(MediaMetadata data) {
        String artist = string(data, MediaMetadata.METADATA_KEY_ARTIST);
        if (artist.isEmpty()) artist = string(data, MediaMetadata.METADATA_KEY_DISPLAY_SUBTITLE);
        return artist.isEmpty() ? string(data, MediaMetadata.METADATA_KEY_ALBUM_ARTIST) : artist;
    }
    private static String string(MediaMetadata data, String key) {
        CharSequence value = data.getText(key);
        return text(value, 1024);
    }

    /** The session's own artwork bitmap as hex JPEG at most 512 px, or "". */
    private static String art(MediaMetadata data) {
        if (data == null) return "";
        Bitmap bitmap = data.getBitmap(MediaMetadata.METADATA_KEY_ART);
        if (bitmap == null) bitmap = data.getBitmap(MediaMetadata.METADATA_KEY_ALBUM_ART);
        if (bitmap == null) bitmap = data.getBitmap(MediaMetadata.METADATA_KEY_DISPLAY_ICON);
        if (bitmap == null || bitmap.getWidth() <= 0 || bitmap.getHeight() <= 0) return "";
        try {
            int longest = Math.max(bitmap.getWidth(), bitmap.getHeight());
            Bitmap scaled = bitmap;
            if (longest > ART_SIZE) {
                float scale = (float) ART_SIZE / longest;
                scaled = Bitmap.createScaledBitmap(bitmap,
                        Math.max(1, Math.round(bitmap.getWidth() * scale)),
                        Math.max(1, Math.round(bitmap.getHeight() * scale)), true);
            }
            ByteArrayOutputStream jpeg = new ByteArrayOutputStream();
            boolean ok = scaled.compress(Bitmap.CompressFormat.JPEG, 90, jpeg);
            if (scaled != bitmap) scaled.recycle();
            byte[] bytes = jpeg.toByteArray();
            // Hex doubles it; stay well inside one frame.
            if (!ok || bytes.length > MAX_FRAME / 4) return "";
            StringBuilder hex = new StringBuilder(bytes.length * 2);
            for (byte b : bytes) {
                hex.append(Character.forDigit((b >> 4) & 15, 16)).append(Character.forDigit(b & 15, 16));
            }
            return hex.toString();
        } catch (Exception e) { return ""; }
    }

    /** The launcher activity Droidloom's desktop entry for this package names, or "". */
    private String component(String pkg) {
        Intent launch = context.getPackageManager().getLaunchIntentForPackage(pkg);
        return launch == null || launch.getComponent() == null ? "" : launch.getComponent().flattenToString();
    }

    /** Main thread. */
    private void command(JSONObject message) {
        try {
            if (!"command".equals(message.getString("type"))) return;
            Player player;
            synchronized (lock) { player = players.get(message.getInt("id")); }
            if (player == null) return;
            MediaController.TransportControls controls = player.controller.getTransportControls();
            switch (message.getString("action")) {
                case "play": controls.play(); break;
                case "pause": controls.pause(); break;
                case "play_pause": {
                    PlaybackState state = player.controller.getPlaybackState();
                    if (state != null && state.getState() == PlaybackState.STATE_PLAYING) controls.pause();
                    else controls.play();
                    break;
                }
                case "stop": controls.stop(); break;
                case "next": controls.skipToNext(); break;
                case "previous": controls.skipToPrevious(); break;
                case "seek": controls.seekTo(Math.max(0, message.getLong("position"))); break;
                case "raise": raise(player.controller); break;
                default: break;
            }
        } catch (Exception e) { Log.w(TAG, "Media command unavailable: " + e.getClass().getSimpleName()); }
    }

    private void raise(MediaController controller) throws Exception {
        ActivityOptions options = ActivityOptions.makeBasic().setPendingIntentBackgroundActivityStartMode(
                ActivityOptions.MODE_BACKGROUND_ACTIVITY_START_ALLOW_ALWAYS);
        PendingIntent activity = controller.getSessionActivity();
        if (activity != null) { activity.send(context, 0, null, null, null, null, options.toBundle()); return; }
        Intent launch = context.getPackageManager().getLaunchIntentForPackage(controller.getPackageName());
        if (launch == null) return;
        launch.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK | Intent.FLAG_ACTIVITY_RESET_TASK_IF_NEEDED);
        context.startActivityAsUser(launch, options.toBundle(), UserHandle.of(UserHandle.myUserId()));
    }

    private static String text(CharSequence source, int max) {
        if (source == null) return "";
        String value = source.toString().replace("\u0000", "");
        if (value.length() <= max) return value;
        int end = max;
        if (Character.isHighSurrogate(value.charAt(end - 1))) end--;
        return value.substring(0, end);
    }
    private static JSONObject read(DataInputStream input) throws Exception {
        int length = input.readInt();
        if (length <= 0 || length > 4096) throw new IllegalArgumentException();
        byte[] bytes = new byte[length];
        input.readFully(bytes);
        return new JSONObject(new String(bytes, StandardCharsets.UTF_8));
    }
    private static void send(DataOutputStream out, JSONObject message) throws Exception {
        byte[] bytes = message.toString().getBytes(StandardCharsets.UTF_8);
        if (bytes.length > MAX_FRAME) throw new IllegalArgumentException("Media frame too large");
        out.writeInt(bytes.length);
        out.write(bytes);
        out.flush();
    }
    private static void closeSocket(HostChannel socket) {
        try { socket.close(); } catch (Exception ignored) { }
    }
    @Override public void close() {
        stopped = true;
        connected = false;
        HostChannel current = socket;
        if (current != null) closeSocket(current);
        synchronized (lock) { lock.notifyAll(); }
        main.post(() -> {
            try { sessions.removeOnActiveSessionsChangedListener(listener); } catch (Exception ignored) { }
            for (MediaSession.Token token : new ArrayList<>(byToken.keySet())) drop(token);
        });
    }
    public void dump(PrintWriter out) {
        synchronized (lock) {
            out.println("DROIDLOOM_MEDIA_ABI=" + ABI + "; mediaConnected=" + connected
                    + " mediaPlayers=" + players.size() + " mediaPublished=" + published.size());
        }
    }
}
