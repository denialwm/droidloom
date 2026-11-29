/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui;

import android.content.Context;
import android.content.ContextWrapper;
import android.content.res.Resources;
import android.graphics.Bitmap;
import android.graphics.Canvas;
import android.graphics.Color;
import android.graphics.Paint;
import android.media.MediaMetadata;
import android.media.session.MediaSession;
import android.media.session.MediaSessionManager;
import android.media.session.PlaybackState;
import android.os.Handler;
import android.os.Looper;
import android.os.SystemClock;

/**
 * A media session with no app and no sound, for checking the host's MPRIS
 * player end to end. Run as Android shell or root:
 * `CLASSPATH=DroidloomSystemUIProbe.jar app_process / com.android.systemui.MediaProbe [SECONDS]`.
 * It plays a 3-minute track with artwork, prints every transport command it
 * receives as `COMMAND name [position]`, follows it, and ends the session
 * after SECONDS (default 120).
 */
public final class MediaProbe {
    private static final long DURATION = 180_000;
    private static final long ACTIONS = PlaybackState.ACTION_PLAY | PlaybackState.ACTION_PAUSE
            | PlaybackState.ACTION_PLAY_PAUSE | PlaybackState.ACTION_SKIP_TO_NEXT
            | PlaybackState.ACTION_SKIP_TO_PREVIOUS | PlaybackState.ACTION_SEEK_TO
            | PlaybackState.ACTION_STOP;
    private static MediaSession session;
    private static int state = PlaybackState.STATE_PLAYING, track = 1;
    private static long position, at;

    /** Enough of a context for a session owned by the shell package. */
    private static final class ShellContext extends ContextWrapper {
        private MediaSessionManager manager;
        ShellContext() { super(null); }
        @Override public String getPackageName() { return "com.android.shell"; }
        @Override public String getOpPackageName() { return "com.android.shell"; }
        @Override public Resources getResources() { return Resources.getSystem(); }
        @Override public int getUserId() { return 0; }
        @Override public Context getApplicationContext() { return this; }
        @Override public Object getSystemService(String name) {
            if (!Context.MEDIA_SESSION_SERVICE.equals(name)) return null;
            if (manager == null) manager = new MediaSessionManager(this);
            return manager;
        }
    }

    private static long now() {
        return state == PlaybackState.STATE_PLAYING
                ? Math.min(DURATION, position + SystemClock.elapsedRealtime() - at) : position;
    }
    private static void set(int next, long where) {
        state = next;
        position = Math.max(0, Math.min(DURATION, where));
        at = SystemClock.elapsedRealtime();
        session.setPlaybackState(new PlaybackState.Builder().setActions(ACTIONS)
                .setState(state, position, state == PlaybackState.STATE_PLAYING ? 1f : 0f, at).build());
    }
    private static void metadata() {
        Bitmap art = Bitmap.createBitmap(600, 600, Bitmap.Config.ARGB_8888);
        Canvas canvas = new Canvas(art);
        canvas.drawColor(Color.rgb(48, 96, 192));
        Paint paint = new Paint();
        paint.setColor(track % 2 == 0 ? Color.rgb(64, 192, 96) : Color.rgb(240, 160, 32));
        canvas.drawRect(150, 150, 450, 450, paint);
        session.setMetadata(new MediaMetadata.Builder()
                .putString(MediaMetadata.METADATA_KEY_MEDIA_ID, "probe-" + track)
                .putString(MediaMetadata.METADATA_KEY_TITLE, "Droidloom media probe " + track)
                .putString(MediaMetadata.METADATA_KEY_ARTIST, "Droidloom")
                .putString(MediaMetadata.METADATA_KEY_ALBUM, "MPRIS bridge")
                .putLong(MediaMetadata.METADATA_KEY_DURATION, DURATION)
                .putBitmap(MediaMetadata.METADATA_KEY_ART, art).build());
    }
    private static void print(String line) {
        System.out.println(line);
        System.out.flush();
    }

    public static void main(String[] args) throws Exception {
        long seconds = args.length > 0 ? Long.parseLong(args[0]) : 120;
        Looper.prepareMainLooper();
        Handler main = new Handler(Looper.getMainLooper());
        session = new MediaSession(new ShellContext(), "droidloom-media-probe");
        session.setCallback(new MediaSession.Callback() {
            @Override public void onPlay() { print("COMMAND play"); set(PlaybackState.STATE_PLAYING, now()); }
            @Override public void onPause() { print("COMMAND pause"); set(PlaybackState.STATE_PAUSED, now()); }
            @Override public void onStop() { print("COMMAND stop"); set(PlaybackState.STATE_STOPPED, 0); }
            @Override public void onSeekTo(long where) { print("COMMAND seek " + where); set(state, where); }
            @Override public void onSkipToNext() { print("COMMAND next"); track++; metadata(); set(state, 0); }
            @Override public void onSkipToPrevious() {
                print("COMMAND previous");
                track = Math.max(1, track - 1);
                metadata();
                set(state, 0);
            }
        }, main);
        metadata();
        set(PlaybackState.STATE_PLAYING, 0);
        session.setActive(true);
        print("SESSION active");
        main.postDelayed(() -> {
            session.release();
            print("SESSION released");
            Looper.getMainLooper().quitSafely();
        }, seconds * 1000);
        Looper.loop();
    }
}
