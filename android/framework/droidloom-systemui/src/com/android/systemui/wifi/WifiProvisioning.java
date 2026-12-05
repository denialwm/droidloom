/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui.wifi;

import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.SharedPreferences;
import android.net.ConnectivityManager;
import android.net.Network;
import android.net.NetworkCapabilities;
import android.net.NetworkRequest;
import android.net.wifi.WifiConfiguration;
import android.net.wifi.WifiManager;
import android.os.Handler;
import android.os.Looper;
import android.os.SystemClock;
import android.os.UserManager;
import android.util.Log;

/**
 * Joins the cell to Droidloom's access point and keeps it joined; the rules
 * are in {@link DroidloomNetwork}. Checks run after the user unlocks (the
 * preferences live in credential storage), then whenever Wi-Fi reports a
 * change: its store load, a network's status, Wi-Fi turning on.
 */
public final class WifiProvisioning {
    private static final String TAG = "DroidloomWifi";
    private static final String SSID = "\"Droidloom\"";

    private final Context context;
    private final Handler main = new Handler(Looper.getMainLooper());
    private final Runnable check = this::check;
    private DroidloomNetwork network;
    private BroadcastReceiver unlocked;
    private BroadcastReceiver changed;
    private ConnectivityManager.NetworkCallback joined;

    public WifiProvisioning(Context context) {
        this.context = context;
    }

    public void start() {
        if (context.getSystemService(UserManager.class).isUserUnlocked()) {
            main.post(this::watch);
            return;
        }
        unlocked = new BroadcastReceiver() {
            @Override public void onReceive(Context context, Intent intent) {
                context.unregisterReceiver(this);
                unlocked = null;
                watch();
            }
        };
        context.registerReceiver(unlocked, new IntentFilter(Intent.ACTION_USER_UNLOCKED),
                Context.RECEIVER_NOT_EXPORTED);
    }

    public void close() {
        if (unlocked != null) context.unregisterReceiver(unlocked);
        unlocked = null;
        if (changed != null) context.unregisterReceiver(changed);
        changed = null;
        stopWaiting();
        main.removeCallbacksAndMessages(null);
    }

    private void watch() {
        if (changed != null) return;
        SharedPreferences preferences =
                context.getSharedPreferences("droidloom-wifi", Context.MODE_PRIVATE);
        network = new DroidloomNetwork(new AndroidWifi(), new DroidloomNetwork.Preferences() {
            @Override public boolean get(String key) {
                return preferences.getBoolean(key, false);
            }
            @Override public void set(String key, boolean value) {
                preferences.edit().putBoolean(key, value).apply();
            }
        });
        changed = new BroadcastReceiver() {
            @Override public void onReceive(Context context, Intent intent) {
                check();
            }
        };
        IntentFilter filter = new IntentFilter(WifiManager.CONFIGURED_NETWORKS_CHANGED_ACTION);
        filter.addAction(WifiManager.WIFI_STATE_CHANGED_ACTION);
        // Registered before the first check, so a store read after it is seen.
        context.registerReceiver(changed, filter, null, main, Context.RECEIVER_NOT_EXPORTED);
        check();
    }

    private void check() {
        main.removeCallbacks(check);
        long delay = network.check(SystemClock.elapsedRealtime());
        if (delay >= 0) main.postDelayed(check, delay);
    }

    private void stopWaiting() {
        if (joined == null) return;
        context.getSystemService(ConnectivityManager.class).unregisterNetworkCallback(joined);
        joined = null;
    }

    private final class AndroidWifi implements DroidloomNetwork.Wifi {
        private final WifiManager wifi = context.getSystemService(WifiManager.class);

        @Override public boolean enabled() {
            return wifi.isWifiEnabled();
        }

        @Override public void turnOn() {
            wifi.setWifiEnabled(true);
        }

        @Override public DroidloomNetwork.Saved find() {
            for (WifiConfiguration config : wifi.getConfiguredNetworks()) {
                if (!SSID.equals(config.SSID)) continue;
                WifiConfiguration.NetworkSelectionStatus status = config.getNetworkSelectionStatus();
                int reason = status.getNetworkSelectionDisableReason();
                return new DroidloomNetwork.Saved(config.networkId, config.allowAutojoin,
                        status.getNetworkSelectionStatus() == WifiConfiguration
                                .NetworkSelectionStatus.NETWORK_SELECTION_ENABLED,
                        reason == WifiConfiguration.NetworkSelectionStatus.DISABLED_BY_WIFI_MANAGER,
                        reason);
            }
            return null;
        }

        @Override public int add() {
            WifiConfiguration config = new WifiConfiguration();
            config.SSID = SSID;
            config.setSecurityParams(WifiConfiguration.SECURITY_TYPE_OPEN);
            // The link's address is the cell's own; a random one would only be
            // refused by the missing vendor HAL.
            config.macRandomizationSetting = WifiConfiguration.RANDOMIZATION_NONE;
            // Saved disabled: the first connection is the explicit join, which
            // can be accepted unvalidated; auto-join's could not.
            return wifi.addNetwork(config);
        }

        @Override public void join(int id) {
            if (joined == null) {
                ConnectivityManager connectivity =
                        context.getSystemService(ConnectivityManager.class);
                joined = new ConnectivityManager.NetworkCallback() {
                    @Override public void onAvailable(Network available) {
                        // Saves noInternetAccessExpected on the network, so a
                        // failed check no longer disables it. Nothing happens
                        // when it validated meanwhile.
                        connectivity.setAcceptUnvalidated(available, true, true);
                        stopWaiting();
                        network.accepted();
                    }
                };
                // Called at once when Wi-Fi is already connected.
                connectivity.registerNetworkCallback(new NetworkRequest.Builder()
                        .addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
                        .build(), joined, main);
            }
            wifi.connect(id, null);
        }

        @Override public void log(String message) {
            Log.i(TAG, message);
        }
    }
}
