/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui.keyguard;

import android.app.Service;
import android.app.trust.TrustManager;
import android.content.Intent;
import android.os.Bundle;
import android.os.Handler;
import android.os.IBinder;
import android.os.Looper;
import android.os.RemoteException;
import android.os.SystemProperties;
import com.android.internal.policy.*;
import com.android.internal.widget.LockPatternUtils;
import com.android.systemui.Unsupported;
import com.android.systemui.compat.EmptyKeyguard;
import java.io.FileDescriptor;
import java.io.PrintWriter;
import java.util.ArrayList;
import java.util.concurrent.Executor;
import java.util.concurrent.Executors;

/**
 * Native desktop owns locking. The Android credential Droidloom manages is verified by the
 * framework at each start (DroidloomCredential); until then, or with a credential the user set
 * in Android, the cell is reported locked. The keyguard also shows while the host session is
 * locked, so Android locks the keys that need an unlocked device.
 */
public final class KeyguardService extends Service {
    private static final Handler MAIN = new Handler(Looper.getMainLooper());
    /**
     * Trust answers only once system_server's main thread is free, and at boot Telecom holds that
     * thread for a second. The window manager's calls come one at a time: one that waited for
     * trust would hold back the next, the screen turning on, and Android's start with it.
     */
    private static final Executor TRUST = Executors.newSingleThreadExecutor();
    private volatile int userId;
    private LockPatternUtils locks;
    private final ArrayList<IKeyguardStateCallback> callbacks = new ArrayList<>();
    /** The state trust was last told to read; null once a new listener has joined. */
    private Boolean reported;
    private boolean credentialLocked() {
        return locks.isSecure(userId)
                && !(userId == 0 && "verified".equals(SystemProperties.get("sys.droidloom.credential")));
    }
    private boolean locked() {
        return credentialLocked() || "1".equals(SystemProperties.get("sys.droidloom.host_locked"));
    }
    private void state(IKeyguardStateCallback callback) throws RemoteException {
        if (callback == null) return;
        boolean locked = locked();
        if (credentialLocked()) Unsupported.report("Android credential lock");
        callback.onShowingStateChanged(locked, userId);
        callback.onInputRestrictedStateChanged(locked);
        callback.onTrustedChanged(false);
        callback.onSimSecureStateChanged(false);
    }
    /**
     * The window manager takes the keyguard as showing until this tells it, and trust reads it
     * there: whatever was announced before left trust with a locked device. announce() follows.
     */
    private void monitor(IKeyguardStateCallback callback) throws RemoteException {
        if (callback == null) return;
        synchronized (callbacks) {
            if (!callbacks.contains(callback)) callbacks.add(callback);
            reported = null;
        }
        state(callback);
    }
    private final EmptyKeyguard binder = new EmptyKeyguard() {
        @Override public void addStateMonitorCallback(IKeyguardStateCallback callback)
                throws RemoteException { monitor(callback); announce(); }
        @Override public void verifyUnlock(IKeyguardExitCallback callback) throws RemoteException {
            if (callback != null) callback.onKeyguardExitResult(!locked());
        }
        @Override public void dismiss(IKeyguardDismissCallback callback, CharSequence message)
                throws RemoteException {
            if (callback != null) {
                if (locked()) callback.onDismissError(); else callback.onDismissSucceeded();
            }
        }
        /**
         * The window manager marks the keyguard showing before it asks for the timeout lock, as
         * a phone locks the screen. The host owns locking: the state is told again.
         */
        @Override public void doKeyguardTimeout(Bundle options) { announce(); }
        @Override public void setCurrentUser(int currentUser) { userId = currentUser; }
        @Override public void onScreenTurningOn(int reason, IKeyguardDrawnCallback callback)
                throws RemoteException { if (callback != null) callback.onDrawn(); }
        @Override public void restoreKeyguardState(KeyguardState restored,
                IKeyguardStateCallback callback, IKeyguardDrawnCallback drawn,
                boolean timeoutRequested, Bundle options) throws RemoteException {
            userId = restored.userId;
            monitor(callback);
            if (drawn != null) drawn.onDrawn();
            announce();
            // A timeout requested before SystemUI connected marks the keyguard showing right
            // after this call returns.
            if (timeoutRequested) MAIN.post(KeyguardService.this::announce);
        }
    };
    @Override public void onCreate() {
        super.onCreate();
        locks = new LockPatternUtils(this);
        SystemProperties.addChangeCallback(this::announce);
    }
    /**
     * Resends the state when the credential is verified, a listener joined, or the window manager
     * assumed a lock.
     */
    private void announce() {
        boolean locked;
        synchronized (callbacks) {
            callbacks.removeIf(callback -> {
                try { state(callback); return false; } catch (RemoteException gone) { return true; }
            });
            locked = locked();
            if (Boolean.valueOf(locked).equals(reported)) return;
            reported = locked;
        }
        // The window manager has the state by now. Trust reads it there, works out whether the
        // device is locked and tells Keystore.
        TRUST.execute(() -> getSystemService(TrustManager.class).reportKeyguardShowingChanged());
    }
    @Override public IBinder onBind(Intent intent) { return binder; }
    @Override protected void dump(FileDescriptor fd, PrintWriter out, String[] args) {
        out.println("Droidloom keyguard: user=" + userId + " androidCredentialConfigured=" + locks.isSecure(userId)
                + " locked=" + locked());
    }
}
