/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui.wifi;

/**
 * Keeps the saved network "Droidloom" joined: what to do, decided from what
 * Wi-Fi reports. Plain Java, so the host test drives it with a model of
 * Android's Wi-Fi rules; {@link WifiProvisioning} wires it to Android.
 *
 * Android disables a network for good when its first internet check fails
 * (host offline at first boot, a blocked probe server) and never joins it
 * again by itself. So "Droidloom" is joined as if the user picked it, and that
 * connection is accepted without internet validation, always: Wi-Fi then saves
 * it as expected to have no internet and no failed check disables it. Until
 * an accepted join happened, and whenever Android disabled it anyway, it is
 * joined again, with growing pauses while joins keep failing.
 *
 * A check runs at start and whenever Wi-Fi reports a change (it read its
 * store, a network changed, Wi-Fi turned on). Before Wi-Fi has read its store
 * it lists no networks and refuses to add one, so nothing is decided until
 * its load says so. A "Droidloom" Wi-Fi lost (it writes 10 s after an add) is
 * saved again; one the user forgot stays forgotten. Wi-Fi is turned on once
 * per cell; after that, Wi-Fi off is the user's choice.
 */
public final class DroidloomNetwork {
    /** First pause between joins; it doubles while joins fail, up to {@link #JOIN_MAX_MS}. */
    public static final long JOIN_INTERVAL_MS = 10_000;
    public static final long JOIN_MAX_MS = 300_000;
    static final String PROVISIONED = "wifi_provisioned";
    static final String FORGOTTEN = "wifi_forgotten";
    static final String ACCEPTED = "wifi_accepted_unvalidated";

    /** The saved "Droidloom" as Wi-Fi reports it. */
    public static final class Saved {
        public final int id;
        public final boolean autojoin;
        public final boolean enabled;
        /** Disabled through WifiManager, as a new network is until it is first joined. */
        public final boolean disabledByWifiManager;
        public final int disableReason;

        public Saved(int id, boolean autojoin, boolean enabled, boolean disabledByWifiManager,
                int disableReason) {
            this.id = id;
            this.autojoin = autojoin;
            this.enabled = enabled;
            this.disabledByWifiManager = disabledByWifiManager;
            this.disableReason = disableReason;
        }
    }

    public interface Wifi {
        boolean enabled();
        void turnOn();
        /** The saved "Droidloom", or null. */
        Saved find();
        /** Saves "Droidloom"; below 0 when Wi-Fi refuses, as it does before reading its store. */
        int add();
        /**
         * Joins as the user would, which also clears a disable, and accepts the
         * resulting connection unvalidated, always; then calls {@link #accepted}.
         */
        void join(int id);
        void log(String message);
    }

    public interface Preferences {
        boolean get(String key);
        void set(String key, boolean value);
    }

    private final Wifi wifi;
    private final Preferences preferences;
    // "Droidloom" was saved while this process watched; a later absence is a
    // removal, not a store that has not been read.
    private boolean seen;
    private long lastJoin = Long.MIN_VALUE;
    private long pause = JOIN_INTERVAL_MS;

    public DroidloomNetwork(Wifi wifi, Preferences preferences) {
        this.wifi = wifi;
        this.preferences = preferences;
    }

    /** Returns the delay until the next check is due, or -1 when only Wi-Fi's changes need one. */
    public long check(long now) {
        Saved saved = wifi.find();
        if (saved == null) {
            if (seen) {
                seen = false;
                preferences.set(FORGOTTEN, true);
                wifi.log("network Droidloom was removed; it stays removed");
                return -1;
            }
            if (preferences.get(FORGOTTEN)) return -1;
            // Refused until Wi-Fi has read its store; its load reports a change.
            if (wifi.add() < 0) return -1;
            wifi.log("network Droidloom saved");
            preferences.set(ACCEPTED, false);
            saved = wifi.find();
            if (saved == null) return -1;
        } else if (preferences.get(FORGOTTEN)) {
            // Saved again by the user: theirs to join, ours to keep.
            preferences.set(FORGOTTEN, false);
            preferences.set(ACCEPTED, false);
        }
        seen = true;
        if (!preferences.get(PROVISIONED)) {
            wifi.turnOn();
            preferences.set(PROVISIONED, true);
            wifi.log("Wi-Fi on");
        }
        boolean accepted = preferences.get(ACCEPTED);
        if (!wifi.enabled() || !saved.autojoin) return -1;
        if (accepted && (saved.enabled || saved.disabledByWifiManager)) return -1;
        if (lastJoin != Long.MIN_VALUE) {
            long since = now - lastJoin;
            if (since < pause) return pause - since;
            // Soon after the last join, that one did not hold: wait longer.
            pause = since < 2 * pause ? Math.min(2 * pause, JOIN_MAX_MS) : JOIN_INTERVAL_MS;
        }
        lastJoin = now;
        wifi.log(accepted
                ? "network Droidloom was disabled (reason " + saved.disableReason
                        + "); joining it again"
                : "joining network Droidloom");
        wifi.join(saved.id);
        // Checked again when due, in case the join changed nothing Wi-Fi reports.
        return pause;
    }

    /** The joined connection was accepted unvalidated, always. */
    public void accepted() {
        preferences.set(ACCEPTED, true);
    }
}
