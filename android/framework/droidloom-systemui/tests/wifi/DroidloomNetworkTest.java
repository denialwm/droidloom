/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui.wifi;

import java.util.HashMap;
import java.util.Map;

/**
 * Host test of DroidloomNetwork against a model of Android's Wi-Fi, after
 * WifiConfigManager, ClientModeImpl and ConnectivityService: no networks and
 * no adds before the store is read; a new network saved disabled by
 * WifiManager; connect() enables and leaves a connection to the same network
 * alone; a failed internet check disables a network never validated and not
 * expected without internet for good, one not recently selected for a while,
 * and neither disconnects; accepting unvalidated saves "expected without
 * internet" unless the connection validated. Every Wi-Fi change is followed
 * by a check, as its broadcast does on a phone.
 */
public final class DroidloomNetworkTest {
    static final int NO_INTERNET_TEMPORARY = 4;
    static final int NO_INTERNET_PERMANENT = 6;
    static final int DHCP_FAILURE = 3;
    static final int BY_WIFI_MANAGER = 7;

    static final class Net {
        int id;
        boolean noInternetExpected, autojoin = true, enabled, everValidated, recent;
        int reason = BY_WIFI_MANAGER;
    }

    static final class Model implements DroidloomNetwork.Wifi {
        DroidloomNetwork network;
        boolean storeRead, wifiOn, hostOnline, connected, validated, explicit;
        // Android's first internet check ends before the join's accept arrives.
        boolean checkBeatsAccept;
        Net net;
        int nextId = 1, adds, joins, turnOns, nonExplicitAccepts;

        @Override public boolean enabled() { return wifiOn; }
        @Override public void turnOn() { wifiOn = true; turnOns++; }
        @Override public DroidloomNetwork.Saved find() {
            if (!storeRead || net == null) return null;
            return new DroidloomNetwork.Saved(net.id, net.autojoin, net.enabled,
                    !net.enabled && net.reason == BY_WIFI_MANAGER, net.reason);
        }
        @Override public int add() {
            if (!storeRead) return -1;
            net = new Net();
            net.id = nextId++;
            adds++;
            return net.id;
        }
        @Override public void join(int id) {
            joins++;
            net.enabled = true;
            net.reason = 0;
            net.recent = true;
            if (!wifiOn) return;
            if (!connected) {
                connected = true;
                explicit = true;
                if (checkBeatsAccept) validate();
            }
            // The callback sees the connection, new or already there.
            if (!validated) {
                if (!explicit) nonExplicitAccepts++;
                net.noInternetExpected = true;
            }
            network.accepted();
            validate();
        }
        @Override public void log(String message) { }

        /** Auto-join: picks only an enabled network that allows it. */
        void autojoin() {
            if (!wifiOn || connected || net == null || !net.enabled || !net.autojoin) return;
            connected = true;
            explicit = false;
            net.recent = false;
            validate();
        }

        /** NetworkMonitor's verdict and ClientModeImpl's answer to a failed one. */
        void validate() {
            if (!connected) return;
            validated = hostOnline;
            if (validated) {
                net.everValidated = true;
                net.enabled = true;
                net.reason = 0;
            } else if (!net.everValidated && !net.noInternetExpected) {
                disable(NO_INTERNET_PERMANENT);
            } else if (!net.recent && !net.noInternetExpected) {
                disable(NO_INTERNET_TEMPORARY);
            }
        }

        void disable(int reason) {
            net.enabled = false;
            net.reason = reason;
        }

        /** The link went away, as when the supervisor restarts. */
        void drop() {
            connected = validated = false;
        }

        void remove() {
            net = null;
            drop();
        }

        /** A network saved on an earlier boot, enabled. */
        void saved() {
            net = new Net();
            net.id = nextId++;
            net.enabled = true;
            net.reason = 0;
        }
    }

    static final class Prefs implements DroidloomNetwork.Preferences {
        final Map<String, Boolean> values = new HashMap<>();
        @Override public boolean get(String key) { return values.getOrDefault(key, false); }
        @Override public void set(String key, boolean value) { values.put(key, value); }
    }

    static Model model;
    static Prefs prefs;
    static DroidloomNetwork network;
    static long now = 1_000_000;

    static void cell() {
        model = new Model();
        prefs = new Prefs();
        restart();
    }

    /** SystemUI starts again; Wi-Fi and the preferences stay. */
    static void restart() {
        network = new DroidloomNetwork(model, prefs);
        model.network = network;
    }

    /** A Wi-Fi change: its broadcast checks, auto-join runs, both until nothing moves. */
    static long settle() {
        long due = -1;
        for (int i = 0; i < 4; i++) {
            due = network.check(now);
            model.autojoin();
        }
        return due;
    }

    /** Time passes until the check a join asked for. */
    static void later(long ms) {
        now += ms;
        settle();
    }

    static void expect(boolean condition, String what) {
        if (!condition) throw new AssertionError(what);
    }

    /** The model reproduces the field failure, so the cases below mean something. */
    static void modelReproducesStuckCell() {
        cell();
        model.storeRead = model.wifiOn = true;
        model.saved();
        model.autojoin();
        expect(!model.net.enabled && model.net.reason == NO_INTERNET_PERMANENT,
                "model: a network auto-joined while the host is offline is disabled for good");
        model.drop();
        model.hostOnline = true;
        model.autojoin();
        expect(!model.connected, "model: a disabled network is not joined again");
    }

    static void hostOfflineAtFirstBootThenOnline(boolean checkBeatsAccept) {
        cell();
        model.checkBeatsAccept = checkBeatsAccept;
        // SystemUI starts before Wi-Fi has read its store.
        settle();
        expect(model.adds == 0 && model.turnOns == 0 && !prefs.get(DroidloomNetwork.PROVISIONED),
                "nothing is decided before the store is read");
        expect(!prefs.get(DroidloomNetwork.FORGOTTEN), "an unread store is not a removal");
        model.storeRead = true;
        settle();
        expect(model.adds == 1 && model.turnOns == 1 && prefs.get(DroidloomNetwork.PROVISIONED),
                "saved and Wi-Fi on once the store is read");
        long due = settle();
        expect(model.joins == 1 && model.connected && model.explicit,
                "joined explicitly once Wi-Fi is on");
        expect(model.net.noInternetExpected && prefs.get(DroidloomNetwork.ACCEPTED),
                "accepted without internet validation");
        if (checkBeatsAccept) {
            expect(!model.net.enabled && due > 0, "the lost race leaves it disabled for now");
            later(due);
        }
        expect(model.connected && !model.validated && model.net.enabled,
                "joined and kept while the host is offline");
        model.drop();
        settle();
        expect(model.connected && model.net.enabled, "joined again after the link drops");
        later(DroidloomNetwork.JOIN_MAX_MS);
        model.hostOnline = true;
        model.validate();
        settle();
        expect(model.connected && model.validated, "validated once the host is online");
        expect(model.adds == 1 && model.joins == (checkBeatsAccept ? 2 : 1)
                && model.turnOns == 1 && model.nonExplicitAccepts == 0, "no extra work");
    }

    static void earlierReleaseCellDisabledForGood() {
        cell();
        model.wifiOn = true;
        model.saved();
        model.disable(NO_INTERNET_PERMANENT);
        prefs.set(DroidloomNetwork.PROVISIONED, true);
        settle();
        expect(!model.connected && model.joins == 0, "waits for the store");
        model.storeRead = true;
        settle();
        expect(model.joins == 1 && model.connected && model.net.noInternetExpected,
                "joined and accepted while the host is offline");
        expect(model.adds == 0 && model.turnOns == 0, "kept, Wi-Fi left as the user set it");
        model.drop();
        settle();
        expect(model.connected && model.net.enabled && model.joins == 1,
                "auto-join takes it from here");
        model.hostOnline = true;
        model.validate();
        expect(model.validated, "validated once the host is online");
    }

    static void earlierReleaseCellAutojoined() {
        // Joined by auto-join and validated, never accepted.
        cell();
        model.storeRead = model.wifiOn = model.hostOnline = true;
        model.saved();
        model.autojoin();
        prefs.set(DroidloomNetwork.PROVISIONED, true);
        settle();
        expect(model.joins == 1 && prefs.get(DroidloomNetwork.ACCEPTED) && model.connected,
                "joined once, without leaving the connection");
        expect(!model.net.noInternetExpected, "a validated connection saves nothing");
        // Later, once the join no longer counts as recent, the host is offline
        // and Android disables it for a while.
        model.net.recent = false;
        model.hostOnline = false;
        model.validate();
        expect(!model.net.enabled && model.net.reason == NO_INTERNET_TEMPORARY, "model");
        later(DroidloomNetwork.JOIN_MAX_MS);
        expect(model.joins == 2 && model.net.enabled && model.net.noInternetExpected,
                "joined again and accepted");
        model.drop();
        model.hostOnline = true;
        settle();
        expect(model.connected && model.validated, "online again with no restart");
    }

    static void savedNetworkLostAfterProvisioning() {
        cell();
        model.storeRead = model.wifiOn = true;
        prefs.set(DroidloomNetwork.PROVISIONED, true);
        prefs.set(DroidloomNetwork.ACCEPTED, true);
        settle();
        expect(model.adds == 1 && model.joins == 1 && model.connected
                && model.net.noInternetExpected, "a network Wi-Fi never wrote is saved again");
        expect(model.turnOns == 0, "Wi-Fi is turned on only once per cell");

        model.wifiOn = false;
        model.drop();
        model.remove();
        restart();
        settle();
        expect(!model.wifiOn && model.joins == 1 && model.adds == 2, "Wi-Fi off stays off");
    }

    static void forgottenStaysForgotten() {
        cell();
        model.storeRead = model.wifiOn = true;
        settle();
        model.remove();
        settle();
        expect(model.net == null && prefs.get(DroidloomNetwork.FORGOTTEN), "removal is kept");
        restart();
        settle();
        expect(model.net == null && model.adds == 1, "and kept across restarts");
        model.add();
        model.join(model.net.id);
        settle();
        expect(!prefs.get(DroidloomNetwork.FORGOTTEN), "saving it again clears the removal");
    }

    static void disabledWhileRunning() {
        cell();
        model.storeRead = model.wifiOn = true;
        settle();
        later(DroidloomNetwork.JOIN_MAX_MS);
        int joins = model.joins;
        // The supervisor's DHCP did not answer while it restarted.
        model.drop();
        model.disable(DHCP_FAILURE);
        expect(network.check(now) == DroidloomNetwork.JOIN_INTERVAL_MS
                && model.joins == joins + 1 && model.connected,
                "a network Android disabled is joined again");
        model.drop();
        model.disable(DHCP_FAILURE);
        long delay = network.check(now + 1_000);
        expect(delay == DroidloomNetwork.JOIN_INTERVAL_MS - 1_000 && model.joins == joins + 1,
                "joins are spaced");
        now += 1_000 + delay;
        expect(network.check(now) == 2 * DroidloomNetwork.JOIN_INTERVAL_MS
                && model.joins == joins + 2, "and spaced more while they keep failing");

        now += DroidloomNetwork.JOIN_MAX_MS;
        model.drop();
        model.disable(BY_WIFI_MANAGER);
        network.check(now);
        expect(model.joins == joins + 2 && !model.connected, "a disable through WifiManager stands");
        model.disable(DHCP_FAILURE);
        model.net.autojoin = false;
        network.check(now);
        expect(model.joins == joins + 2, "auto-join off stands");
        model.net.autojoin = true;
        model.wifiOn = false;
        network.check(now);
        expect(model.joins == joins + 2, "Wi-Fi off stands");
        model.wifiOn = true;
        expect(network.check(now) == DroidloomNetwork.JOIN_INTERVAL_MS
                && model.joins == joins + 3, "after a quiet while the first pause is short again");
    }

    public static void main(String[] args) {
        modelReproducesStuckCell();
        hostOfflineAtFirstBootThenOnline(false);
        hostOfflineAtFirstBootThenOnline(true);
        earlierReleaseCellDisabledForGood();
        earlierReleaseCellAutojoined();
        savedNetworkLostAfterProvisioning();
        forgottenStaysForgotten();
        disabledWhileRunning();
        System.out.println("PASS: host offline at boot then online (either race order), earlier"
                + " cells, lost and forgotten networks, disables while running");
    }
}
