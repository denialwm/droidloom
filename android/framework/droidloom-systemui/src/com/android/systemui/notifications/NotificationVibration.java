/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui.notifications;

import android.frameworks.vibrator.IVibratorControlService;
import android.frameworks.vibrator.IVibratorController;
import android.frameworks.vibrator.ScaleParam;
import android.frameworks.vibrator.VibrationParam;
import android.os.IBinder;
import android.os.RemoteException;
import android.os.ServiceManager;
import android.util.Log;

/**
 * How strongly Android's notifications vibrate, by the host's setting: a share of what the app
 * asked for, on top of Android's own setting. Android asks for it before each vibration and waits
 * a moment for the answer, so nothing is registered at full strength. An effect Android names
 * instead of describing (VibrationEffect.createPredefined) has no strength to change.
 */
final class NotificationVibration extends IVibratorController.Stub {
    private static final String TAG = "DroidloomNotifications";
    private static final float FULL = 1f;
    private float share = FULL;

    synchronized void set(float wanted) {
        if (wanted == share) return;
        IVibratorControlService service = service();
        if (service == null) return;
        try {
            if (wanted == FULL) {
                service.unregisterVibratorController(this);
            } else {
                if (share == FULL) service.registerVibratorController(this);
                service.setVibrationParams(scaled(wanted), this);
            }
            share = wanted;
        } catch (RemoteException e) {
            Log.w(TAG, "Vibration strength unavailable: " + e.getClass().getSimpleName());
        }
    }

    synchronized float share() { return share; }

    @Override public void requestVibrationParams(int types, long deadline, IBinder request)
            throws RemoteException {
        IVibratorControlService service = service();
        if (service != null) service.onRequestVibrationParamsComplete(request, scaled(share()));
    }

    private static VibrationParam[] scaled(float share) {
        ScaleParam scale = new ScaleParam();
        scale.typesMask = ScaleParam.TYPE_NOTIFICATION;
        scale.scale = share;
        return new VibrationParam[] {VibrationParam.scale(scale)};
    }

    private static IVibratorControlService service() {
        return IVibratorControlService.Stub.asInterface(
                ServiceManager.getService(IVibratorControlService.DESCRIPTOR + "/default"));
    }

    @Override public int getInterfaceVersion() { return VERSION; }
    @Override public String getInterfaceHash() { return HASH; }
}
