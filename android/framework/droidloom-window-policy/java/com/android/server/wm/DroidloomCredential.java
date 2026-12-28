/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.server.wm;

import android.app.Activity;
import android.app.ActivityManager;
import android.app.Notification;
import android.app.NotificationManager;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.IntentSender;
import android.content.pm.ActivityInfo;
import android.content.pm.PackageManager;
import android.hardware.biometrics.BiometricPrompt;
import android.hardware.biometrics.IBiometricSysuiCallback;
import android.os.Binder;
import android.os.Bundle;
import android.os.IBinder;
import android.os.Parcel;
import android.os.Process;
import android.os.RemoteException;
import android.os.ServiceManager;
import android.os.SystemProperties;
import android.os.UserHandle;
import android.os.UserManager;
import android.util.Slog;
import com.android.internal.notification.SystemNotificationChannels;
import com.android.internal.widget.LockPatternUtils;
import com.android.internal.widget.LockscreenCredential;
import com.android.internal.widget.VerifyCredentialResponse;
import java.nio.charset.StandardCharsets;
import java.util.HashMap;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import org.json.JSONException;
import org.json.JSONObject;

/**
 * Android's fingerprint sensor and its auth-bound keys need an Android credential. Droidloom
 * sets a random password nobody types and verifies it at each start, which unlocks user 0 and
 * keeps its secure user ID. Droidloom's supervisor keeps the password where only root reads it
 * and gives it to this process alone, at each start; it never reaches Android's storage. The
 * host's lock screen stays the only lock: SystemUI reports the keyguard gone once {@link #STATE}
 * is "verified", and showing while {@link #HOST_LOCKED} says the host session is locked. Each
 * host unlock verifies the credential again, which unlocks the keys that need an unlocked
 * device. A credential Droidloom did not set is left alone and the cell stays locked, as before.
 *
 * <p>A host user without a password gets no Android lock either: the supervisor says so at each
 * start, a credential Droidloom set at an earlier start is removed with the password root keeps,
 * and {@link #STATE} is "none" once user 0 is unlocked. A password set on the host later brings
 * the credential back at the next start.
 *
 * <p>Whoever asks to confirm the device credential gets the host's own prompt, never Android's
 * credential screen. An app's prompt comes from SystemUI through {@link #PROMPT_SERVICE}; Settings'
 * confirmations are caught where they start ({@link #intercept}). Each is announced to the
 * supervisor on the framework's credential-events socket. The host asks the user for their own
 * password and root checks it; the supervisor's answer comes back as a framework operation, and
 * this process then verifies Droidloom's password as Android's credential screen would have
 * verified the typed one, so Gatekeeper attests the prompt or hands Settings what it asked for.
 * Settings' screens that would change the lock open nothing and say that the host's lock
 * protects Android.
 */
final class DroidloomCredential {
    static final String STATE = "sys.droidloom.credential";
    static final String HOST_LOCKED = "sys.droidloom.host_locked";
    private static final String VERIFIED = "verified", NONE = "none", LOCKED = "locked";
    private static final String TAG = "DroidloomCredential";
    private static final int LENGTH = 32;
    private static final Object LOCK = new Object();
    private static String sPassword;
    /** Whether the host user has a password, as the supervisor last said. */
    private static boolean sLock = true;
    private static boolean sBooted, sApplied, sAwaitingUnlock;
    static final String PROMPT_SERVICE = "droidloom.credential";
    static final String PROMPT_DESCRIPTOR = "droidloom.credential.prompts";
    static final int PROMPT_ASK = IBinder.FIRST_CALL_TRANSACTION, PROMPT_END = PROMPT_ASK + 1;
    private static final int MAX_TEXT = 512;
    /** Prompts the host shows, by ID; guarded by {@link #LOCK}. */
    private static final Map<Long, Prompt> PROMPTS = new HashMap<>();
    /** Settings' confirmations count from here, apart from BiometricService's request IDs. */
    private static long sNextConfirmation = 1L << 62;

    /** A prompt the host shows, and what its answer does. */
    private interface Prompt {
        /** Runs on {@link #WORKER}. */
        void answered(Context context, boolean confirmed);
        /** The user turned from the fingerprint to the host's prompt. */
        default void chosen() { }
    }

    /** BiometricPrompt, from SystemUI: a confirmed prompt is attested for its operation. */
    private static final class AppPrompt implements Prompt {
        final IBiometricSysuiCallback receiver;
        final long operation;
        AppPrompt(IBiometricSysuiCallback receiver, long operation) {
            this.receiver = receiver; this.operation = operation;
        }

        @Override public void answered(Context context, boolean confirmed) {
            byte[] attestation = confirmed ? attest(context, operation) : null;
            try {
                if (attestation == null) {
                    receiver.onDialogDismissed(BiometricPrompt.DISMISSED_REASON_USER_CANCEL, null);
                    return;
                }
                // As Android's own dialog does when it turns to the credential: the sensors stop.
                receiver.onDeviceCredentialPressed();
                receiver.onDialogDismissed(
                        BiometricPrompt.DISMISSED_REASON_CREDENTIAL_CONFIRMED, attestation);
            } catch (RemoteException error) {
                Slog.w(TAG, "Credential prompt result not delivered", error);
            }
        }

        @Override public void chosen() {
            try {
                receiver.onDeviceCredentialPressed();
            } catch (RemoteException error) {
                Slog.w(TAG, "Credential choice not delivered", error);
            }
        }
    }

    /** LockPatternUtils refuses to verify on the main thread; one worker keeps the order. */
    private static final ExecutorService WORKER = Executors.newSingleThreadExecutor(
            runnable -> { Thread thread = new Thread(runnable, TAG); thread.setDaemon(true); return thread; });

    /**
     * Applies once user 0 reached its locked boot and the supervisor gave the password; verifying
     * the credential is what unlocks the user.
     */
    static void register(Context context) {
        BroadcastReceiver receiver = new BroadcastReceiver() {
            @Override public void onReceive(Context ignored, Intent intent) {
                if (getSendingUserId() != 0) return;
                if (Intent.ACTION_USER_UNLOCKED.equals(intent.getAction())) {
                    WORKER.execute(DroidloomCredential::unlocked);
                    return;
                }
                synchronized (LOCK) { sBooted = true; }
                applyWhenReady(context);
            }
        };
        IntentFilter filter = new IntentFilter(Intent.ACTION_LOCKED_BOOT_COMPLETED);
        filter.addAction(Intent.ACTION_USER_UNLOCKED);
        context.registerReceiver(receiver, filter, Context.RECEIVER_NOT_EXPORTED);
        ServiceManager.addService(PROMPT_SERVICE, new PromptService(context));
    }

    /** SystemUI's prompts, from SystemUI alone. */
    private static final class PromptService extends Binder {
        private final Context context;
        private int systemUi = -1;
        PromptService(Context context) { this.context = context; }

        private int systemUi() {
            if (systemUi < 0) {
                long identity = Binder.clearCallingIdentity();
                try {
                    systemUi = UserHandle.getAppId(context.getPackageManager()
                            .getPackageUid("com.android.systemui", 0));
                } catch (PackageManager.NameNotFoundException error) {
                    return -1;
                } finally {
                    Binder.restoreCallingIdentity(identity);
                }
            }
            return systemUi;
        }

        @Override protected boolean onTransact(int code, Parcel data, Parcel reply, int flags)
                throws RemoteException {
            if (code != PROMPT_ASK && code != PROMPT_END) {
                return super.onTransact(code, data, reply, flags);
            }
            if (UserHandle.getAppId(Binder.getCallingUid()) != systemUi()) {
                throw new SecurityException("Only SystemUI shows credential prompts");
            }
            data.enforceInterface(PROMPT_DESCRIPTOR);
            if (code == PROMPT_END) {
                end(data.readLong());
                return true;
            }
            IBiometricSysuiCallback receiver =
                    IBiometricSysuiCallback.Stub.asInterface(data.readStrongBinder());
            long id = data.readLong();
            int user = data.readInt();
            long operation = data.readLong();
            String owner = data.readString(), title = data.readString(),
                    description = data.readString();
            boolean fingerprint = data.readBoolean();
            boolean shown = receiver != null && user == 0 && id > 0 && id < (1L << 62)
                    && ask(context, id, new AppPrompt(receiver, operation), owner, title,
                            description, fingerprint);
            if (reply != null) {
                reply.writeNoException();
                reply.writeBoolean(shown);
            }
            return true;
        }
    }

    private static String bounded(CharSequence text) {
        if (text == null) return "";
        String plain = text.toString();
        return plain.length() > MAX_TEXT ? plain.substring(0, MAX_TEXT) : plain;
    }

    /** The app's name as the user knows it; the package name when it has none. */
    private static String label(Context context, String owner) {
        if (owner == null) return "";
        long identity = Binder.clearCallingIdentity();
        try {
            PackageManager packages = context.getPackageManager();
            return packages.getApplicationLabel(packages.getApplicationInfo(owner, 0)).toString();
        } catch (PackageManager.NameNotFoundException error) {
            return owner;
        } finally {
            Binder.restoreCallingIdentity(identity);
        }
    }

    /**
     * Announces a prompt to the supervisor; false when the host cannot show it, which is also
     * when Droidloom keeps no lock for a host user without a password.
     */
    private static boolean ask(Context context, long id, Prompt prompt, String owner,
            CharSequence title, CharSequence description, boolean fingerprint) {
        if (password() == null || !lock()) return false;
        byte[] record;
        try {
            record = new JSONObject()
                    .put("ask", id)
                    .put("app", bounded(label(context, owner)))
                    .put("title", bounded(title))
                    .put("description", bounded(description))
                    .put("fingerprint", fingerprint)
                    .toString().getBytes(StandardCharsets.UTF_8);
        } catch (JSONException error) {
            return false;
        }
        synchronized (LOCK) {
            if (PROMPTS.containsKey(id)) return false;
            PROMPTS.put(id, prompt);
        }
        if (DroidloomFrameworkNative.credentialAsk(id, record)) return true;
        synchronized (LOCK) { PROMPTS.remove(id); }
        return false;
    }

    /** BiometricService ended the prompt, by a fingerprint or an app that gave up. */
    private static void end(long id) {
        synchronized (LOCK) { PROMPTS.remove(id); }
        DroidloomFrameworkNative.credentialEnd(id);
    }

    /** The supervisor's answer, after root checked what the user typed on the host. */
    static String answer(Context context, long id, boolean confirmed) {
        Prompt prompt;
        synchronized (LOCK) { prompt = PROMPTS.remove(id); }
        if (prompt == null) throw new IllegalStateException("No such credential prompt");
        DroidloomFrameworkNative.credentialEnd(id);
        WORKER.execute(() -> prompt.answered(context, confirmed));
        return "answered";
    }

    /**
     * The user turned from the fingerprint to the host's screen lock, as with Android's own
     * button: BiometricService stops the sensors and waits for the credential.
     */
    static String chosen(long id) {
        Prompt prompt;
        synchronized (LOCK) { prompt = PROMPTS.get(id); }
        if (prompt == null) throw new IllegalStateException("No such credential prompt");
        WORKER.execute(prompt::chosen);
        return "chosen";
    }

    private static byte[] attest(Context context, long operation) {
        String stored = password();
        if (stored == null) return null;
        LockPatternUtils locks = new LockPatternUtils(context);
        try (LockscreenCredential credential = LockscreenCredential.createPassword(stored)) {
            VerifyCredentialResponse verified = locks.verifyCredential(
                    credential, 0, LockPatternUtils.VERIFY_FLAG_REQUEST_GK_PW_HANDLE);
            if (!verified.isMatched()) {
                Slog.w(TAG, "Android's credential no longer matches Droidloom's");
                return null;
            }
            long handle = verified.getGatekeeperPasswordHandle();
            try {
                VerifyCredentialResponse attested =
                        locks.verifyGatekeeperPasswordHandle(handle, operation, 0);
                return attested.isMatched() ? attested.getGatekeeperHAT() : null;
            } finally {
                locks.removeGatekeeperPasswordHandle(handle);
            }
        } catch (Exception error) {
            Slog.e(TAG, "Credential prompt not attested", error);
            return null;
        }
    }

    // Settings' own names: its confirmation screens, the screens that change the lock, and what
    // ChooseLockSettingsHelper puts in the intent of a confirmation.
    private static final String SETTINGS = "com.android.settings";
    private static final String SETTINGS_PASSWORD = SETTINGS + ".password.";
    private static final Set<String> CONFIRM_SCREENS = Set.of(
            SETTINGS_PASSWORD + "ConfirmLockPassword",
            SETTINGS_PASSWORD + "ConfirmLockPassword$InternalActivity",
            SETTINGS_PASSWORD + "ConfirmLockPattern",
            SETTINGS_PASSWORD + "ConfirmLockPattern$InternalActivity");
    private static final Set<String> LOCK_SCREENS = Set.of(
            SETTINGS_PASSWORD + "ChooseLockGeneric",
            SETTINGS_PASSWORD + "ChooseLockGeneric$InternalActivity",
            SETTINGS_PASSWORD + "ChooseLockPassword",
            SETTINGS_PASSWORD + "ChooseLockPattern",
            SETTINGS_PASSWORD + "SetNewPasswordActivity");
    /** SubSettings opens ChooseLockGeneric's fragment by this extra. */
    private static final String SUB_SETTINGS = SETTINGS + ".SubSettings";
    private static final String SHOW_FRAGMENT = ":settings:show_fragment";
    private static final String CONFIRM_TEXT = SETTINGS + ".ConfirmCredentials.";
    private static final String RETURN_CREDENTIALS = "return_credentials";
    private static final String FORCE_VERIFY = "force_verify";
    private static final String REQUEST_HANDLE = "request_gk_pw_handle";
    private static final String REQUEST_REPAIR_MODE = "request_write_repair_mode_pw";
    private static final String HANDLE = "gk_pw_handle";
    private static final String TOKEN = "hw_auth_token";
    private static final int NOTICE = 1;
    private static final long NOTICE_TIMEOUT_MS = 15_000;

    /**
     * Settings' confirmation as ConfirmLockPassword would answer it: a check, or a verification
     * that returns a Gatekeeper password handle or an auth token when the caller asked for one.
     * The result goes where the screen's own would have gone.
     */
    private static final class Confirmation implements Prompt {
        final ActivityTaskManagerService service;
        final ActivityRecord resultTo;
        final String resultWho;
        final int requestCode;
        final boolean verify;
        final int flags;
        /** {@link #HANDLE}, {@link #TOKEN}, or null for the result code alone. */
        final String extra;
        /** What Settings would start once the credential is confirmed. */
        final IntentSender next;

        Confirmation(ActivityTaskManagerService service, ActivityRecord resultTo, String resultWho,
                int requestCode, boolean verify, int flags, String extra, IntentSender next) {
            this.service = service; this.resultTo = resultTo; this.resultWho = resultWho;
            this.requestCode = requestCode; this.verify = verify; this.flags = flags;
            this.extra = extra; this.next = next;
        }

        @Override public void answered(Context context, boolean confirmed) {
            Intent data = confirmed ? confirm(context) : null;
            deliver(data != null ? Activity.RESULT_OK : Activity.RESULT_CANCELED, data);
            if (data == null || next == null) return;
            try {
                next.sendIntent(context, 0, null, null, null);
            } catch (IntentSender.SendIntentException error) {
                Slog.w(TAG, "The activity after the confirmation did not start", error);
            }
        }

        private Intent confirm(Context context) {
            String stored = password();
            if (stored == null) return null;
            LockPatternUtils locks = new LockPatternUtils(context);
            try (LockscreenCredential credential = LockscreenCredential.createPassword(stored)) {
                VerifyCredentialResponse response = verify
                        ? locks.verifyCredential(credential, 0, flags)
                        : locks.checkCredential(credential, 0, null);
                if (!response.isMatched()) {
                    Slog.w(TAG, "Android's credential no longer matches Droidloom's");
                    return null;
                }
                Intent data = new Intent();
                if (HANDLE.equals(extra)) {
                    data.putExtra(HANDLE, response.getGatekeeperPasswordHandle());
                } else if (TOKEN.equals(extra)) {
                    data.putExtra(TOKEN, response.getGatekeeperHAT());
                }
                return data;
            } catch (Exception error) {
                Slog.e(TAG, "Settings' confirmation not verified", error);
                return null;
            }
        }

        void deliver(int code, Intent data) {
            if (resultTo == null) return;
            synchronized (service.mGlobalLock) {
                if (resultTo.finishing) return;
                resultTo.sendResult(Process.INVALID_UID, resultWho, requestCode, code, data,
                        null /* callerToken */, null /* dataGrants */, null /* callerInfo */);
            }
        }
    }

    /**
     * Called by ActivityStarter, under the window manager's lock, before an activity starts.
     * True when Droidloom answers the start itself and nothing is to start: a confirmation of
     * the credential Droidloom manages, which the host asks for, or a screen that would change
     * the lock. Settings is left alone while the cell has a credential Droidloom did not set.
     */
    static boolean intercept(ActivityTaskManagerService service, Intent intent, ActivityInfo target,
            int userId, ActivityRecord resultTo, String resultWho, int requestCode) {
        if (target == null || userId != 0 || !SETTINGS.equals(target.packageName)) return false;
        String state = SystemProperties.get(STATE);
        if (!VERIFIED.equals(state) && !NONE.equals(state)) return false;
        if (!LOCK_SCREENS.contains(target.name) && !CONFIRM_SCREENS.contains(target.name)
                && !SUB_SETTINGS.equals(target.name)) {
            return false;
        }
        Context context = service.mContext;
        try {
            String fragment = SUB_SETTINGS.equals(target.name)
                    ? intent.getStringExtra(SHOW_FRAGMENT) : null;
            if (LOCK_SCREENS.contains(target.name)
                    || (fragment != null && fragment.startsWith(SETTINGS_PASSWORD + "ChooseLock"))) {
                if (resultTo != null) {
                    resultTo.sendResult(Process.INVALID_UID, resultWho, requestCode,
                            Activity.RESULT_CANCELED, null, null, null, null);
                }
                boolean none = NONE.equals(state);
                WORKER.execute(() -> notice(context, none));
                return true;
            }
            if (!VERIFIED.equals(state) || !CONFIRM_SCREENS.contains(target.name)
                    || intent.getBooleanExtra(CONFIRM_TEXT + "isRemoteLockscreenValidation", false)
                    || intent.getIntExtra(Intent.EXTRA_USER_ID, 0) != 0) {
                return false;
            }
            boolean internal = target.name.endsWith("$InternalActivity");
            boolean returnCredentials = intent.getBooleanExtra(RETURN_CREDENTIALS, false);
            boolean verify, refused;
            int flags = 0;
            String extra = null;
            if (intent.getBooleanExtra(REQUEST_HANDLE, false)) {
                // Biometric enrollment and settings: Gatekeeper's password handle.
                verify = true;
                refused = !internal;
                if (returnCredentials) {
                    flags = LockPatternUtils.VERIFY_FLAG_REQUEST_GK_PW_HANDLE;
                    extra = HANDLE;
                }
            } else if (intent.getBooleanExtra(FORCE_VERIFY, false)) {
                // Storage migration and repair mode: a verification, and a token when asked.
                verify = true;
                refused = !internal;
                if (intent.getBooleanExtra(REQUEST_REPAIR_MODE, false)) {
                    flags = LockPatternUtils.VERIFY_FLAG_WRITE_REPAIR_MODE_PW;
                }
                if (returnCredentials) extra = TOKEN;
            } else {
                // A check. Only the screens that change the lock ask for the credential itself,
                // and Droidloom's never leaves this process.
                verify = false;
                refused = internal && returnCredentials;
            }
            CharSequence titled = intent.getCharSequenceExtra(CONFIRM_TEXT + "title");
            CharSequence title = titled != null
                    ? titled : intent.getCharSequenceExtra(CONFIRM_TEXT + "header");
            CharSequence description = intent.getCharSequenceExtra(CONFIRM_TEXT + "details");
            IntentSender next = intent.getParcelableExtra(Intent.EXTRA_INTENT, IntentSender.class);
            String owner = resultTo != null ? resultTo.packageName : target.packageName;
            Confirmation confirmation = new Confirmation(service, resultTo, resultWho, requestCode,
                    verify, flags, extra, next);
            if (refused) {
                Slog.w(TAG, "Settings asked for Android's credential itself; refused");
                confirmation.deliver(Activity.RESULT_CANCELED, null);
                return true;
            }
            long id;
            synchronized (LOCK) { id = sNextConfirmation++; }
            WORKER.execute(() -> {
                if (!ask(context, id, confirmation, owner, title, description, false)) {
                    Slog.w(TAG, "The host cannot confirm the credential now");
                    confirmation.deliver(Activity.RESULT_CANCELED, null);
                }
            });
            return true;
        } catch (RuntimeException error) {
            Slog.w(TAG, "Unreadable credential request for " + target.name, error);
            return false;
        }
    }

    /** One line in place of the screens that change the lock, as a notification on the host. */
    private static Bundle transientExtras() {
        Bundle extras = new Bundle();
        extras.putBoolean("droidloom.transient", true);
        return extras;
    }

    private static void notice(Context context, boolean none) {
        NotificationManager notifications = context.getSystemService(NotificationManager.class);
        if (notifications == null) return;
        Notification notification = new Notification.Builder(context,
                        SystemNotificationChannels.SECURITY)
                .setSmallIcon(com.android.internal.R.drawable.ic_lock)
                .setContentTitle("Screen lock")
                .setContentText(none
                        ? "Android has no lock because your Linux account has no password."
                        : "Your Linux session's lock protects Android.")
                .setAutoCancel(true)
                // A banner only: Droidloom SystemUI sends it to the host as
                // transient, and Android drops it after the banner too.
                .addExtras(transientExtras())
                .setTimeoutAfter(NOTICE_TIMEOUT_MS)
                .build();
        notifications.notifyAsUser(TAG, NOTICE, notification, UserHandle.SYSTEM);
    }

    /**
     * The supervisor's password, and whether the host user has a password of their own; the
     * framework control listener takes requests from root only.
     */
    static String received(Context context, String password, boolean lock) {
        if (password.length() != LENGTH) throw new IllegalArgumentException("Invalid credential");
        synchronized (LOCK) { sPassword = password; sLock = lock; }
        applyWhenReady(context);
        return "credential";
    }
    private static String password() {
        synchronized (LOCK) { return sPassword; }
    }
    private static boolean lock() {
        synchronized (LOCK) { return sLock; }
    }
    private static void applyWhenReady(Context context) {
        synchronized (LOCK) {
            if (!sBooted || sPassword == null || sApplied) return;
            sApplied = true;
        }
        WORKER.execute(() -> apply(context));
    }
    private static void apply(Context context) {
        LockPatternUtils locks = new LockPatternUtils(context);
        String stored = password();
        String state = LOCKED;
        try {
            boolean secure = locks.isSecure(0);
            if (lock()) {
                boolean verified = false;
                if (secure) {
                    try (LockscreenCredential credential =
                            LockscreenCredential.createPassword(stored)) {
                        verified = locks.verifyCredential(credential, 0, 0).isMatched();
                    }
                    if (!verified) Slog.w(TAG, "Android's credential no longer matches Droidloom's");
                } else {
                    try (LockscreenCredential credential =
                                    LockscreenCredential.createPassword(stored);
                            LockscreenCredential none = LockscreenCredential.createNone()) {
                        verified = locks.setLockCredential(credential, none, 0);
                    }
                    if (verified) Slog.i(TAG, "Android credential set");
                }
                if (verified) state = VERIFIED;
            } else if (!secure) {
                state = NONE;
            } else {
                // The host user's password is gone: the credential Droidloom set goes too, and a
                // credential Droidloom did not set stays, with the cell locked.
                try (LockscreenCredential credential = LockscreenCredential.createPassword(stored);
                        LockscreenCredential none = LockscreenCredential.createNone()) {
                    if (locks.verifyCredential(credential, 0, 0).isMatched()
                            && locks.setLockCredential(none, credential, 0)) {
                        Slog.i(TAG, "Android credential removed: the host user has no password");
                        state = NONE;
                    } else {
                        Slog.w(TAG, "Android has a credential Droidloom did not set; it stays");
                    }
                }
            }
        } catch (Exception error) {
            Slog.e(TAG, "Android credential unavailable", error);
        }
        if (NONE.equals(state)) {
            // Without a credential Android unlocks user 0 by itself; Droidloom's apps wait for it.
            synchronized (LOCK) { sAwaitingUnlock = true; }
            UserManager users = context.getSystemService(UserManager.class);
            if (users != null && users.isUserUnlocked(UserHandle.SYSTEM)) unlocked();
            return;
        }
        SystemProperties.set(STATE, state);
        announce();
    }
    /** User 0 is unlocked; without a credential that is when the cell is ready. */
    private static void unlocked() {
        synchronized (LOCK) {
            if (!sAwaitingUnlock) return;
            sAwaitingUnlock = false;
        }
        SystemProperties.set(STATE, NONE);
        announce();
    }
    /**
     * Every app process runs its property callbacks, so SystemUI's keyguard reads the state
     * again. SystemProperties.reportSyspropChanged() reaches only this process.
     */
    private static void announce() {
        Parcel data = Parcel.obtain();
        try {
            ActivityManager.getService().asBinder()
                    .transact(IBinder.SYSPROPS_TRANSACTION, data, null, 0);
        } catch (Exception error) {
            Slog.w(TAG, "Credential state not announced", error);
        } finally {
            data.recycle();
        }
    }
    /** The host session locked or unlocked; Droidloom's supervisor follows logind's hint. */
    static String hostLocked(Context context, boolean locked) {
        WORKER.execute(() -> {
            if (!locked) verify(context);
            SystemProperties.set(HOST_LOCKED, locked ? "1" : "0");
            announce();
        });
        return "locked=" + locked;
    }
    private static void verify(Context context) {
        String stored = password();
        LockPatternUtils locks = new LockPatternUtils(context);
        if (stored == null || !lock() || !locks.isSecure(0)) return;
        try (LockscreenCredential credential = LockscreenCredential.createPassword(stored)) {
            if (!locks.verifyCredential(credential, 0, 0).isMatched()) {
                Slog.w(TAG, "Android's credential no longer matches Droidloom's");
            }
        } catch (Exception error) {
            Slog.e(TAG, "Android credential not verified at the host unlock", error);
        }
    }
    private DroidloomCredential() { }
}
