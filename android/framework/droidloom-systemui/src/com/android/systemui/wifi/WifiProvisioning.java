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
import android.os.UserManager;
import android.util.Log;

/**
 * Joins the cell to Droidloom's access point once: saves the open network
 * "Droidloom" and turns Wi-Fi on. Cells from before Wi-Fi had it off and no
 * network saved. After that the user's choices stand, as on any phone.
 *
 * Android disables a network for good when its first internet check fails
 * (host offline at first boot, a captive portal, a blocked probe server),
 * and nothing checks it again, so the cell stayed offline. At every start a
 * disabled "Droidloom" is joined again as if the user picked it, and kept
 * without internet validation from then on: it is the cell's only uplink.
 */
public final class WifiProvisioning {
    private static final String TAG = "DroidloomWifi";
    private static final String SSID = "\"Droidloom\"";
    private static final String DONE = "wifi_provisioned";
    // Wi-Fi reads its saved networks after the user unlocks; until then
    // addNetwork fails, so a few attempts follow the unlock.
    private static final long RETRY_MS = 2000;
    private static final int ATTEMPTS = 30;

    private final Context context;
    private final Handler main = new Handler(Looper.getMainLooper());
    private final SharedPreferences preferences;
    private BroadcastReceiver unlocked;
    private ConnectivityManager.NetworkCallback rejoined;
    private int attempts;

    public WifiProvisioning(Context context) {
        this.context = context;
        preferences = context.getSharedPreferences("droidloom-wifi", Context.MODE_PRIVATE);
    }

    public void start() {
        if (context.getSystemService(UserManager.class).isUserUnlocked()) {
            main.post(this::attempt);
            return;
        }
        unlocked = new BroadcastReceiver() {
            @Override public void onReceive(Context context, Intent intent) {
                context.unregisterReceiver(this);
                unlocked = null;
                attempt();
            }
        };
        context.registerReceiver(unlocked, new IntentFilter(Intent.ACTION_USER_UNLOCKED),
                Context.RECEIVER_NOT_EXPORTED);
    }

    public void close() {
        if (unlocked != null) context.unregisterReceiver(unlocked);
        unlocked = null;
        stopWaiting();
        main.removeCallbacksAndMessages(null);
    }

    private void attempt() {
        if (preferences.getBoolean(DONE, false)) {
            rejoin();
            return;
        }
        WifiManager wifi = context.getSystemService(WifiManager.class);
        WifiConfiguration config = new WifiConfiguration();
        config.SSID = SSID;
        config.setSecurityParams(WifiConfiguration.SECURITY_TYPE_OPEN);
        // The link's address is the cell's own; a random one would only be
        // refused by the missing vendor HAL.
        config.macRandomizationSetting = WifiConfiguration.RANDOMIZATION_NONE;
        int networkId = wifi.addNetwork(config);
        if (networkId < 0) {
            if (++attempts < ATTEMPTS) {
                main.postDelayed(this::attempt, RETRY_MS);
            } else {
                Log.e(TAG, "Wi-Fi did not accept the Droidloom network");
            }
            return;
        }
        // addNetwork saves a network disabled; auto-join skips it until it is
        // enabled, as Settings does when the user saves one.
        wifi.enableNetwork(networkId, false);
        wifi.setWifiEnabled(true);
        preferences.edit().putBoolean(DONE, true).apply();
        Log.i(TAG, "Wi-Fi on, network Droidloom saved");
    }

    /** Join a "Droidloom" that Android disabled, and keep it unvalidated. */
    private void rejoin() {
        WifiManager wifi = context.getSystemService(WifiManager.class);
        if (!wifi.isWifiEnabled()) return;
        WifiConfiguration saved = null;
        for (WifiConfiguration config : wifi.getConfiguredNetworks()) {
            if (SSID.equals(config.SSID)) saved = config;
        }
        if (saved == null) return;
        WifiConfiguration.NetworkSelectionStatus status = saved.getNetworkSelectionStatus();
        if (status.getNetworkSelectionStatus()
                == WifiConfiguration.NetworkSelectionStatus.NETWORK_SELECTION_ENABLED) {
            return;
        }
        Log.i(TAG, "network Droidloom was disabled (reason "
                + status.getNetworkSelectionDisableReason() + "); joining it again");
        ConnectivityManager connectivity = context.getSystemService(ConnectivityManager.class);
        rejoined = new ConnectivityManager.NetworkCallback() {
            @Override public void onAvailable(Network network) {
                // Accepting it unvalidated, always, saves noInternetAccessExpected
                // on the network, so a failed check no longer disables it.
                // Nothing happens when it validated meanwhile.
                connectivity.setAcceptUnvalidated(network, true, true);
                main.post(WifiProvisioning.this::stopWaiting);
            }
        };
        connectivity.registerNetworkCallback(new NetworkRequest.Builder()
                .addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
                .build(), rejoined, main);
        // Joining as the user would also clears the disable.
        wifi.connect(saved.networkId, null);
    }

    private void stopWaiting() {
        if (rejoined == null) return;
        context.getSystemService(ConnectivityManager.class).unregisterNetworkCallback(rejoined);
        rejoined = null;
    }
}
