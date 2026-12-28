/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.server.wm;

import static android.view.WindowManager.TRANSIT_TO_BACK;
import static android.view.WindowManager.TRANSIT_TO_FRONT;
import static android.view.WindowManager.LayoutParams.FLAG_ALT_FOCUSABLE_IM;
import static android.view.WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON;
import static android.view.WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE;

import android.app.ActivityManager;
import android.app.ActivityOptions;
import android.app.WaitResult;
import android.app.WindowConfiguration;
import android.content.ComponentName;
import android.content.Intent;
import android.content.pm.ActivityInfo;
import android.content.pm.PackageManager;
import android.content.pm.ResolveInfo;
import android.content.res.Configuration;
import android.graphics.Rect;
import android.net.Uri;
import android.os.Binder;
import android.os.Environment;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.IBinder;
import android.os.Process;
import android.os.SystemProperties;
import android.os.SystemClock;
import android.util.AtomicFile;
import android.util.Slog;
import android.view.Display;
import android.view.SurfaceControl;
import android.view.WindowInsets;
import com.android.internal.inputmethod.SoftInputShowHideReason;
import com.android.server.inputmethod.InputMethodManagerInternal;
import java.io.File;
import java.io.FileOutputStream;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.IdentityHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.FutureTask;
import java.util.concurrent.TimeUnit;

/** Framework-owned task publication. No task-list Binder calls or child processes. */
final class DroidloomTaskBackend {
    static final boolean ENABLED = SystemProperties.getBoolean(
            "ro.vendor.droidloom.surfaceflinger_tasks", false);
    private static final String TAG = "DroidloomTasks";
    private static final ComponentName WIDGET_SETUP_ACTIVITY = new ComponentName(
            "com.android.systemui", "com.android.systemui.widgets.WidgetSetupActivity");
    private final ActivityTaskManagerService mService;
    private final Handler mWorker;
    // Accessed only under mService.mGlobalLock.
    private final IdentityHashMap<Task, Long> mIncarnations = new IdentityHashMap<>();
    // The task in front when each task was created, under mService.mGlobalLock.
    private final IdentityHashMap<Task, Task> mCreatedOver = new IdentityHashMap<>();
    private final IdentityHashMap<WaitResult, ActivityRecord> mLaunches = new IdentityHashMap<>();
    // A new system_server in the same boot must not reuse earlier incarnations.
    private long mNextIncarnation = SystemClock.elapsedRealtimeNanos();
    private Task mHostFocused;
    private Task mActivationTarget;
    private long mActivationSerial;
    // The density the host last gave a window, which the next one most
    // likely gets too; 0 is the display's own.
    private int mNewTaskDensity;
    // The size the host last gave a window, for tasks Android has no size for;
    // null until the first one ever. Kept across restarts.
    private Rect mNewTaskBounds = readNewTaskBounds();
    private final Runnable mWriteNewTaskBounds = this::writeNewTaskBounds;
    // Tasks with a shown FLAG_KEEP_SCREEN_ON window, as of the last surface placement.
    private final IdentityHashMap<Task, Boolean> mKeepScreenOn = new IdentityHashMap<>();
    private final IdentityHashMap<Task, Boolean> mPlacedKeepScreenOn = new IdentityHashMap<>();
    // The focused FLAG_ALT_FOCUSABLE_IM overlay window we already hid the IME for,
    // under mService.mGlobalLock.
    private WindowState mHiddenImeForOverlay;
    // Pixels of each task the host's on-screen keyboard covers, under mService.mGlobalLock.
    private final IdentityHashMap<Task, Integer> mKeyboardInsets = new IdentityHashMap<>();
    // Pixels of each task's top and bottom edges the host's status bar and home
    // indicator cover, under mService.mGlobalLock. A task the host has not told
    // yet takes the last values it gave, which its window most likely gets too;
    // a host that never tells has no bars.
    private final IdentityHashMap<Task, int[]> mSystemInsets = new IdentityHashMap<>();
    private int[] mNewTaskSystemInsets = {0, 0};
    // Clockwise quarter turns of each task's host output, as its fixed transform
    // hint, under mService.mGlobalLock.
    private final IdentityHashMap<Task, Integer> mTransformHints = new IdentityHashMap<>();
    // The bounds the host's window gave each task, under mService.mGlobalLock.
    private final IdentityHashMap<Task, Rect> mHostBounds = new IdentityHashMap<>();
    // Accessed only on mWorker. Background tasks retain their existing host window.
    private final IdentityHashMap<Task, Snapshot> mPublished = new IdentityHashMap<>();
    private final IdentityHashMap<Task, Snapshot> mInputPublished = new IdentityHashMap<>();
    private long mEpoch;
    private Task mFocused;
    private long mPublishedActivationSerial;
    private final Runnable mReconcile = this::reconcile;
    private final Runnable mHealth = this::checkConnection;

    private static final IBinder[] NO_PANES = {};

    /**
     * Input tokens of the activities Android lays out beside the task's top one
     * (activity embedding), such as a chat list beside its chat. Input for the
     * task reaches whichever of them it lands on.
     */
    private static IBinder[] otherPanes(Task task, ActivityRecord top) {
        if (!top.isEmbedded()) return NO_PANES;
        final ArrayList<IBinder> panes = new ArrayList<>();
        task.forAllLeafTaskFragments(fragment -> {
            final ActivityRecord record = fragment.getTopNonFinishingActivity();
            if (record != null && record != top && !record.isNoDisplay()) {
                panes.add(record.getInputApplicationHandle(false).token);
            }
        }, true /* traverseTopToBottom */);
        return panes.toArray(NO_PANES);
    }

    private static final class Snapshot {
        final Task token;
        final int id, user, display, parent;
        final long incarnation, activationSerial;
        final String owner;
        final boolean ready, focused, hostFocused, keepScreenOn, fullscreen;
        final Rect bounds;
        final IBinder inputToken;
        final IBinder[] otherPanes;
        Snapshot(Task task, long incarnation, boolean hostFocused, long activationSerial,
                boolean keepScreenOn, Task createdOver, int lastParent, String lastOwner) {
            token = task; id = task.mTaskId; user = task.mUserId;
            display = task.getDisplayId(); this.incarnation = incarnation;
            this.activationSerial = activationSerial;
            ActivityRecord top = task.getTopNonFinishingActivity();
            boolean widgetSetupRoot = WIDGET_SETUP_ACTIVITY.equals(task.realActivity);
            boolean widgetSetupTop = top != null && WIDGET_SETUP_ACTIVITY.equals(top.mActivityComponent);
            if (widgetSetupRoot) {
                // WidgetSetupActivity is a translucent host trampoline that starts
                // the widget provider's configuration activity in this task.
                // Never publish the task as com.android.systemui or android's
                // internal trampoline: pick the top provider activity above root,
                // and preserve its owner during teardown.
                ActivityRecord providerActivity = task.getActivity(
                        record -> !record.finishing
                                && !WIDGET_SETUP_ACTIVITY.equals(record.mActivityComponent)
                                && !"android".equals(record.packageName),
                        true /* traverseTopToBottom */);
                owner = providerActivity != null
                        ? providerActivity.packageName
                        : lastOwner;
            } else {
                owner = task.realActivity == null ? null : task.realActivity.getPackageName();
            }
            bounds = new Rect(task.getBounds());
            inputToken = top == null || top.isNoDisplay() || widgetSetupTop || owner == null
                    || bounds.isEmpty() ? null
                    : top.getInputApplicationHandle(false).token;
            otherPanes = inputToken == null ? NO_PANES : otherPanes(task, top);
            ready = task.isVisibleRequested() && top != null && !top.isNoDisplay()
                    && !widgetSetupTop && owner != null;
            focused = task.isFocused();
            this.hostFocused = hostFocused;
            this.keepScreenOn = keepScreenOn;
            // The app hid the status bar, as a game does: the host shows the
            // task's window fullscreen until the app shows the bar again.
            // WindowState republishes the task when that request changes.
            WindowState main = top == null ? null : top.findMainWindow();
            fullscreen = main != null && !main.isRequestedVisible(WindowInsets.Type.statusBars());
            // As on Android, a task that does not cover the one it opened over,
            // such as a dialog, leaves that task running: the host gets it as
            // the window's parent. Only when that task's app started it, so a
            // launch from the host is never a dialog of the app it replaces.
            // A finished dialog keeps its parent until its window goes, so
            // the host hands the front back to that task.
            ActivityRecord root = task.getRootActivity();
            parent = widgetSetupRoot ? 0
                    : top == null ? lastParent
                    : top.occludesParent() || root == null || createdOver == null
                    || !createdOver.isAttached() || root.launchedFromUid != createdOver.effectiveUid
                    ? 0 : createdOver.mTaskId;
        }
        long[] publish(boolean activate) {
            return DroidloomTaskNative.registerTask(id, incarnation, user, display, owner, activate,
                    keepScreenOn, parent, fullscreen);
        }
        boolean sameInput(Snapshot other) {
            return other != null && incarnation == other.incarnation && display == other.display
                    && inputToken == other.inputToken && bounds.equals(other.bounds)
                    && Arrays.equals(otherPanes, other.otherPanes);
        }
        boolean publishInput() {
            return inputToken != null && DroidloomInputNative.publish(
                    id, incarnation, display, bounds, inputToken, otherPanes);
        }
    }

    DroidloomTaskBackend(ActivityTaskManagerService service) {
        mService = service;
        HandlerThread thread = new HandlerThread(TAG);
        thread.start();
        mWorker = new Handler(thread.getLooper());
        new DroidloomFrameworkControl(service, this);
        synchronized (service.mGlobalLock) {
            // The last one registered is asked first.
            service.mTaskSupervisor.getLaunchParamsController()
                    .registerModifier(this::hostBounds);
        }
        schedule();
        mWorker.postDelayed(mHealth, 5000);
        // This receiver sleeps in native socket I/O at idle. It never performs
        // publication or holds WMS's lock while waiting/acknowledging records.
        new Thread(this::receiveCommands, TAG + "Control").start();
    }

    /**
     * Android lays a task out again whenever an activity is started into it,
     * as when its app is opened while it runs, and would give it the bounds
     * the app's manifest asks for. The host's window does not follow, so a
     * task the host has sized keeps those bounds.
     *
     * An app opened for the first time has none yet. It starts at the size the
     * host last gave a window: many games choose what they draw at from the
     * size they start with and keep it, so one that starts at Android's small
     * default is stretched once its window's size arrives. The size a launch
     * asks for and the one Android saved for the app go first.
     */
    private int hostBounds(Task task, ActivityInfo.WindowLayout layout, ActivityRecord activity,
            ActivityRecord source, ActivityOptions options, ActivityStarter.Request request,
            int phase, LaunchParamsController.LaunchParams current,
            LaunchParamsController.LaunchParams out) {
        if (phase != LaunchParamsController.LaunchParamsModifier.PHASE_BOUNDS) {
            return LaunchParamsController.LaunchParamsModifier.RESULT_SKIP;
        }
        final Rect bounds = task == null ? null : mHostBounds.get(task);
        if (bounds == null) {
            final boolean application = task != null ? task.isActivityTypeStandardOrUndefined()
                    : activity != null && activity.isActivityTypeStandardOrUndefined();
            if (mNewTaskBounds == null || !application || !current.mBounds.isEmpty()) {
                return LaunchParamsController.LaunchParamsModifier.RESULT_SKIP;
            }
            out.set(current);
            out.mBounds.set(mNewTaskBounds);
            // Android fits a size without its display inside that display's margins.
            if (out.mPreferredTaskDisplayArea == null) {
                out.mPreferredTaskDisplayArea =
                        mService.mRootWindowContainer.getDefaultTaskDisplayArea();
            }
            return LaunchParamsController.LaunchParamsModifier.RESULT_CONTINUE;
        }
        out.set(current);
        out.mBounds.set(bounds);
        out.mBoundsSet = true;
        out.mWindowingMode = task.getWindowingMode();
        out.mPreferredTaskDisplayArea = task.getDisplayArea();
        return LaunchParamsController.LaunchParamsModifier.RESULT_DONE;
    }

    private static AtomicFile newTaskBoundsFile() {
        return new AtomicFile(new File(Environment.getDataSystemDirectory(),
                "droidloom-window-size"));
    }

    private static Rect readNewTaskBounds() {
        try {
            final String[] size = new String(newTaskBoundsFile().readFully(),
                    StandardCharsets.US_ASCII).trim().split("x");
            final Rect bounds = new Rect(0, 0, Integer.parseInt(size[0]),
                    Integer.parseInt(size[1]));
            return bounds.isEmpty() || bounds.right > 16384 || bounds.bottom > 16384
                    ? null : bounds;
        } catch (IOException | RuntimeException error) {
            return null; // none written yet, or not one of ours
        }
    }

    private void writeNewTaskBounds() {
        final Rect bounds;
        synchronized (mService.mGlobalLock) { bounds = mNewTaskBounds; }
        final AtomicFile file = newTaskBoundsFile();
        FileOutputStream out = null;
        try {
            out = file.startWrite();
            out.write((bounds.width() + "x" + bounds.height()).getBytes(StandardCharsets.US_ASCII));
            file.finishWrite(out);
        } catch (IOException error) {
            file.failWrite(out);
            Slog.w(TAG, "Could not keep the host's window size", error);
        }
    }

    // Notification hooks may run under WMS locks: only enqueue/coalesce here.
    void schedule() {
        mWorker.removeCallbacks(mReconcile);
        mWorker.post(mReconcile);
    }

    /**
     * Surface placement of the default display visits a window. Android keeps
     * the screen on while a shown window has FLAG_KEEP_SCREEN_ON; here that is
     * per task, and the host keeps its displays on while the task's window is
     * visible there. Android's obscuring order is ignored: the host knows
     * which windows are seen.
     */
    void placeWindow(WindowState window) {
        if ((window.mAttrs.flags & FLAG_KEEP_SCREEN_ON) == 0 || !window.mHasSurface
                || !window.isDisplayed()) return;
        final Task task = window.getTask();
        if (task != null) mPlacedKeepScreenOn.put(task, Boolean.TRUE);
    }

    /** Surface placement ended: republish when a task's keep-screen-on changed. */
    void windowsPlaced() {
        if (!mPlacedKeepScreenOn.keySet().equals(mKeepScreenOn.keySet())) {
            mKeepScreenOn.clear();
            mKeepScreenOn.putAll(mPlacedKeepScreenOn);
            schedule();
        }
        mPlacedKeepScreenOn.clear();
        hideImeBehindFocusedOverlay();
    }

    /**
     * Droidloom uses Android's freeform windowing mode inside system_server so
     * each task can match its host window's bounds and stay resumed beside
     * others, while apps present as ordinary windows on the host rather than
     * Android split-screen panes. Reporting FREEFORM to apps makes
     * Activity.isInMultiWindowMode() true everywhere, causing apps like
     * Telegram to skip hiding the keyboard for in-app panels and disable
     * normal layouts. Translate FREEFORM to FULLSCREEN on client-facing copies
     * while preserving MULTI_WINDOW (embedded panes) and PINNED (PiP).
     */
    static Configuration clientConfiguration(Configuration config) {
        if (!ENABLED || config == null
                || config.windowConfiguration.getWindowingMode()
                        != WindowConfiguration.WINDOWING_MODE_FREEFORM) {
            return config;
        }
        final Configuration copy = new Configuration(config);
        copy.windowConfiguration.setWindowingMode(WindowConfiguration.WINDOWING_MODE_FULLSCREEN);
        return copy;
    }

    /**
     * On stock Android, a focusable window with FLAG_ALT_FOCUSABLE_IM (such as
     * Telegram's attachment sheet or a modal popup menu) renders above the IME
     * window while leaving the underlying window's IME open behind it. In
     * Droidloom the whole task composites under the host's on-screen keyboard,
     * so leaving that IME open covers the overlay and steals touches from it.
     * Hide the IME through IMMS so the app, IMMS, headless IME, and host
     * keyboard stay synchronized.
     */
    private void hideImeBehindFocusedOverlay() {
        final DisplayContent display = mService.mRootWindowContainer.getDefaultDisplay();
        if (display == null) {
            mHiddenImeForOverlay = null;
            return;
        }
        final WindowState focus = display.mCurrentFocus;
        final InputTarget imeTarget = display.getImeInputTarget();
        final WindowState imeWindow = imeTarget == null ? null : imeTarget.getWindowState();
        final boolean overlayOverIme = focus != null
                && focus.getTask() != null
                && (focus.mAttrs.flags & FLAG_ALT_FOCUSABLE_IM) != 0
                && (focus.mAttrs.flags & FLAG_NOT_FOCUSABLE) == 0
                && imeWindow != null
                && imeWindow.isRequestedVisible(WindowInsets.Type.ime());
        if (!overlayOverIme) {
            mHiddenImeForOverlay = null;
            return;
        }
        if (focus == mHiddenImeForOverlay) {
            return;
        }
        mHiddenImeForOverlay = focus;
        InputMethodManagerInternal.get().hideInputMethod(
                SoftInputShowHideReason.HIDE_UNSPECIFIED_WINDOW, Display.DEFAULT_DISPLAY);
    }

    void launchCompleted(WaitResult result, ActivityRecord record) {
        if (mLaunches.containsKey(result)) mLaunches.put(result, record);
    }

    private Snapshot snapshot(Task task) {
        Long incarnation = mIncarnations.get(task);
        if (incarnation == null) {
            if (mNextIncarnation == Long.MAX_VALUE) throw new IllegalStateException("Task epoch exhausted");
            incarnation = ++mNextIncarnation;
            mIncarnations.put(task, incarnation);
        }
        Snapshot published = mPublished.get(task);
        return new Snapshot(task, incarnation, task == mHostFocused,
                task == mActivationTarget ? mActivationSerial : 0,
                mKeepScreenOn.containsKey(task), mCreatedOver.get(task),
                published == null ? 0 : published.parent,
                published == null ? null : published.owner);
    }

    private ArrayList<Snapshot> snapshot() {
        ArrayList<Snapshot> tasks = new ArrayList<>();
        IdentityHashMap<Task, Boolean> live = new IdentityHashMap<>();
        synchronized (mService.mGlobalLock) {
            if (mHostFocused != null && !mHostFocused.isFocused()) mHostFocused = null;
            mService.mRootWindowContainer.forAllLeafTasks(task -> {
                if (task.mTaskId > 0 && task.mUserId == 0 && task.getDisplayId() == 0
                        && task.isActivityTypeStandard() && task.realActivity != null) {
                    live.put(task, true);
                    tasks.add(snapshot(task));
                }
            }, true);
            mIncarnations.keySet().retainAll(live.keySet());
            mCreatedOver.keySet().retainAll(live.keySet());
            mKeyboardInsets.keySet().retainAll(live.keySet());
            mSystemInsets.keySet().retainAll(live.keySet());
            mTransformHints.keySet().retainAll(live.keySet());
            mHostBounds.keySet().retainAll(live.keySet());
            if (mActivationTarget != null && !live.containsKey(mActivationTarget)) {
                mActivationTarget = null;
            }
        }
        return tasks;
    }

    private void reconcile() {
        // Copy Android facts first. Rust socket waits never hold the global lock.
        ArrayList<Snapshot> tasks = snapshot();
        IdentityHashMap<Task, Snapshot> live = new IdentityHashMap<>();
        for (Snapshot task : tasks) live.put(task.token, task);
        boolean retry = false;
        // Invalidate input before attempting any potentially deferred graphics
        // retirement. Native dispatch/cancellation runs outside WMS's lock.
        for (Map.Entry<Task, Snapshot> entry : new ArrayList<>(mInputPublished.entrySet())) {
            Snapshot current = live.get(entry.getKey());
            if (current == null || current.inputToken == null) {
                Snapshot old = entry.getValue();
                if (DroidloomInputNative.retire(old.id, old.incarnation)) mInputPublished.remove(entry.getKey());
                else retry = true;
            }
        }
        for (Snapshot task : tasks) {
            if (task.inputToken == null || task.sameInput(mInputPublished.get(task.token))) continue;
            if (task.publishInput()) mInputPublished.put(task.token, task);
            else retry = true;
        }
        Task focused = null;
        for (Snapshot task : tasks) if (task.focused && task.ready) focused = task.token;
        for (Map.Entry<Task, Snapshot> entry : new ArrayList<>(mPublished.entrySet())) {
            if (!live.containsKey(entry.getKey())) {
                Snapshot task = entry.getValue();
                if (DroidloomTaskNative.retireTask(task.id, task.incarnation)) {
                    mPublished.remove(entry.getKey());
                } else {
                    // A retiring task must not starve publication of live apps.
                    retry = true;
                }
            }
        }
        for (Snapshot task : tasks) {
            if (task.owner == null || (!task.ready && !mPublished.containsKey(task.token))) continue;
            final boolean requested = task.activationSerial > mPublishedActivationSerial;
            final boolean activate = task.focused
                    && (requested || (task.token != mFocused && !task.hostFocused));
            if (task.publish(activate) != null) {
                mPublished.put(task.token, task);
                if (task.focused) mFocused = task.token;
                if (activate && requested) mPublishedActivationSerial = task.activationSerial;
            }
            else { retry = true; break; }
        }
        if (retry) mWorker.postDelayed(mReconcile, 1000);
        else mFocused = focused;
    }

    private void checkConnection() {
        // Health only: enumerate tasks on events or connection changes, never at idle.
        long epoch = DroidloomTaskNative.epoch();
        if (epoch != mEpoch || epoch == 0) {
            mEpoch = epoch;
            schedule();
        }
        mWorker.postDelayed(mHealth, 5000);
    }

    private void receiveCommands() {
        while (true) {
            long[] command = DroidloomTaskNative.nextCommand();
            if (command == null) {
                SystemClock.sleep(1000); // reconnect backoff, never an idle task poll
                continue;
            }
            try {
                applyCommand(command);
            } catch (RuntimeException error) {
                Slog.w(TAG, "Rejected host window command for task " + command[1], error);
            } finally {
                // Rejected/stale commands are consumed too. Unacknowledged
                // commands remain retryable if this receiver disconnects.
                DroidloomTaskNative.acknowledgeCommand(command[0]);
            }
        }
    }

    private void applyCommand(long[] command) {
        if (command.length != 7) return;
        if (command[4] == 7) {
            // For the display: it names no task.
            if (command[1] != 0 || command[2] != 0 || command[3] != 0
                    || (command[5] != 0 && (command[5] < 72 || command[5] > 1280))) return;
            setDisplayDensity((int) command[5]);
            return;
        }
        if (command[1] <= 0 || command[1] > Integer.MAX_VALUE
                || command[2] <= 0 || command[3] != 0) return;
        synchronized (mService.mGlobalLock) {
            final Task task = mService.mRootWindowContainer.anyTaskForId((int) command[1],
                    RootWindowContainer.MATCH_ATTACHED_TASK_ONLY);
            if (task == null || !task.isAttached() || task.mUserId != 0
                    || task.getDisplayId() != 0 || !task.isLeafTask()
                    || !task.isActivityTypeStandard() || task.realActivity == null
                    || !Long.valueOf(command[2]).equals(mIncarnations.get(task))) return;
            switch ((int) command[4]) {
                case 1:
                    // Host focus implies the window is shown.
                    setHostHidden(task, false);
                    mActivationTarget = null;
                    mHostFocused = task;
                    mService.setFocusedTask(task.mTaskId, null /* touchedActivity */);
                    if (!task.isFocused()) mHostFocused = null;
                    break;
                case 2:
                    if (command[5] <= 0 || command[5] > 16384
                            || command[6] <= 0 || command[6] > 16384) return;
                    final Rect bounds = new Rect(0, 0, (int) command[5], (int) command[6]);
                    final Rect asked = mHostBounds.put(task, bounds);
                    if (!bounds.equals(mNewTaskBounds)) {
                        mNewTaskBounds = bounds;
                        // Once a window being resized has settled.
                        mWorker.removeCallbacks(mWriteNewTaskBounds);
                        mWorker.postDelayed(mWriteNewTaskBounds, 2000);
                    }
                    // A resize waits for running transitions. A task that still
                    // has these bounds may leave them for the size asked before.
                    if (task.getBounds().equals(bounds)
                            && (asked == null || asked.equals(bounds))) return;
                    task.setResizeMode(ActivityInfo.RESIZE_MODE_RESIZEABLE);
                    // Direct call in system_server: preserve ATMS's existing
                    // Shell transition collection, configuration and surface crop.
                    mService.resizeTask(task.mTaskId, bounds, 0 /* RESIZE_MODE_SYSTEM */);
                    break;
                case 3:
                    mService.removeTask(task, "droidloom-host-close",
                            Process.SYSTEM_UID, Process.INVALID_PID);
                    break;
                case 4:
                case 5:
                    setHostHidden(task, command[4] == 4);
                    if (command[4] == 4) {
                        if (mActivationTarget == task) mActivationTarget = null;
                        // Hiding a task moves Android's focus to the one below
                        // it, such as the app behind a dialog. That is the
                        // host's doing, not that app asking for the front.
                        final Task below =
                                mService.mRootWindowContainer.getTopDisplayFocusedRootTask();
                        final Task leaf = below == null ? null : below.getTopLeafTask();
                        if (leaf != null && leaf != task) mHostFocused = leaf;
                    }
                    break;
                case 6:
                    if (command[5] != 0 && (command[5] < 72 || command[5] > 1280)) return;
                    setHostDensity(task, (int) command[5]);
                    break;
                case 8:
                    if (command[5] < 0 || command[5] > 16384) return;
                    setHostKeyboardInset(task, (int) command[5]);
                    break;
                case 9:
                    if (command[5] < 0 || command[5] > 3) return;
                    setHostTransformHint(task, (int) command[5]);
                    break;
                case 10:
                    if (command[5] < 0 || command[5] > 16384
                            || command[6] < 0 || command[6] > 16384) return;
                    setHostSystemInsets(task, (int) command[5], (int) command[6]);
                    break;
                default:
                    throw new IllegalArgumentException("Unknown host window command");
            }
        }
        schedule();
    }

    /**
     * Task.Builder made an application task, not yet attached. It starts at the
     * density the host expects to give its window, so its first activity is
     * created laid out for it: a density that arrives after the activity started
     * is a configuration change, and relaunches every activity that does not
     * handle one. Set directly, as the builder sets the activity type:
     * onParentChanged resolves it.
     */
    void taskCreated(Task task) {
        if (mNewTaskDensity != 0) {
            task.getRequestedOverrideConfiguration().densityDpi = mNewTaskDensity;
        }
        // Under the global lock, before the new task moves to the front.
        final Task focused = mService.mRootWindowContainer.getTopDisplayFocusedRootTask();
        final Task front = focused == null ? null : focused.getTopLeafTask();
        if (front != null && front != task) mCreatedOver.put(task, front);
    }

    /**
     * The display's density is that of the host's largest output. Processes
     * without an activity, such as browser renderers and services, and the
     * application context lay out at it rather than at a window's, so it
     * must match the windows' or web pages render too small. 0 is Android's
     * own. Tasks keep their own density: theirs is always an override.
     */
    private void setDisplayDensity(int dpi) {
        final WindowManagerService wm = mService.mWindowManager;
        if (dpi == 0) {
            if (wm.getBaseDisplayDensity(0) != wm.getInitialDisplayDensity(0)) {
                wm.clearForcedDisplayDensityForUser(0, 0);
            }
        } else if (wm.getBaseDisplayDensity(0) != dpi) {
            wm.setForcedDisplayDensityForUser(0, dpi, 0);
        }
    }

    /**
     * Lays the task out at the density of the host output its window is on,
     * so it keeps its size in that output's units on every screen. 0 drops
     * the override. An override equal to the display's density stays, so the
     * task keeps it when the display's changes. Activities that do not handle
     * density changes relaunch, as for any configuration change.
     */
    private void setHostDensity(Task task, int dpi) {
        if (dpi != 0) mNewTaskDensity = dpi;
        final int wanted = dpi == 0 ? Configuration.DENSITY_DPI_UNDEFINED : dpi;
        final Configuration requested = task.getRequestedOverrideConfiguration();
        if (requested.densityDpi == wanted) return;
        final Configuration changed = new Configuration(requested);
        changed.densityDpi = wanted;
        task.onRequestedOverrideConfigurationChanged(changed);
        // As WindowOrganizerController does for a configuration-only change.
        task.forAllActivities(r -> {
            if (r.isVisibleRequested()) r.ensureActivityConfiguration(true /* ignoreVisibility */);
        });
        mService.mWindowManager.mWindowPlacerLocked.requestTraversal();
    }

    /**
     * The host output turns the task's window by {@code quarterTurns} clockwise
     * quarter turns on its panel. Android's display here is the window itself
     * and never turns, so its transform hint is always 0 and apps draw upright
     * buffers the host must turn. A fixed hint on the task's surface, as
     * WindowManager sets for fixed-rotation apps, has apps that follow the
     * hint (Vulkan's pre-transform) draw them already turned: the host can
     * then show them on a display plane, as stock Android does. 0 leaves the
     * display's hint.
     */
    private void setHostTransformHint(Task task, int quarterTurns) {
        final Integer previous = mTransformHints.get(task);
        if (previous != null ? previous == quarterTurns : quarterTurns == 0) return;
        final SurfaceControl surface = task.getSurfaceControl();
        if (surface == null) return;
        if (quarterTurns == 0) {
            mTransformHints.remove(task);
            task.getPendingTransaction().unsetFixedTransformHint(surface);
        } else {
            mTransformHints.put(task, quarterTurns);
            task.getPendingTransaction().setFixedTransformHint(surface, quarterTurns);
        }
        task.scheduleAnimation();
    }

    /**
     * How much of the task's bottom edge the host's on-screen keyboard covers,
     * in pixels. InsetsPolicy gives the task's windows an IME source of that
     * height. Under mService.mGlobalLock.
     */
    int keyboardInset(Task task) {
        final Integer height = mKeyboardInsets.get(task);
        return height == null ? 0 : height;
    }

    /**
     * How much of the task's top and bottom edges the host's status bar and home
     * indicator cover, in pixels: {top, bottom}. InsetsPolicy gives the task's
     * windows status and navigation bar sources of these heights, and none where
     * they are 0. Under mService.mGlobalLock.
     */
    int[] systemInsets(Task task) {
        final int[] insets = mSystemInsets.get(task);
        return insets == null ? mNewTaskSystemInsets : insets;
    }

    /**
     * The host's bars over the task changed, as when its window moved to a
     * desktop output or went full screen: the task's windows get their insets
     * again.
     */
    private void setHostSystemInsets(Task task, int top, int bottom) {
        final int[] insets = {top, bottom};
        final int[] before = systemInsets(task);
        mSystemInsets.put(task, insets);
        mNewTaskSystemInsets = insets;
        if (Arrays.equals(before, insets)) return;
        task.forAllWindows(w -> {
            if (w.isReadyToDispatchInsetsState()) w.notifyInsetsChanged();
        }, true /* traverseTopToBottom */);
    }

    /**
     * The host's on-screen keyboard moved: the task's windows get their insets
     * again, as when Android's own keyboard shows or hides. The host no longer
     * moves the window, so the app makes room above the keyboard itself.
     */
    private void setHostKeyboardInset(Task task, int height) {
        if (keyboardInset(task) == height) return;
        if (height == 0) mKeyboardInsets.remove(task);
        else mKeyboardInsets.put(task, height);
        task.forAllWindows(w -> {
            if (w.isReadyToDispatchInsetsState()) w.notifyInsetsChanged();
        }, true /* traverseTopToBottom */);
    }

    /**
     * A minimized host window stops its task, like leaving an app on a phone:
     * activities pause and stop, and stay stopped even if Android reorders tasks.
     * Restoring makes the task visible again; host focus brings it to the front.
     */
    private void setHostHidden(Task task, boolean hidden) {
        final int flag = TaskFragment.FLAG_FORCE_HIDDEN_FOR_TASK_ORG;
        if (((task.mForceHiddenFlags & flag) != 0) == hidden) return;
        // Same transition handling as ATMS.setFocusedTask.
        final ActionChain chain = mService.mChainTracker.startTransit("droidloom-host-visibility");
        final TransitionController transitions = mService.getTransitionController();
        final Transition transition = !chain.isCollecting()
                && !transitions.isFlushing()
                ? transitions.createTransition(hidden ? TRANSIT_TO_BACK : TRANSIT_TO_FRONT) : null;
        if (transition != null) {
            chain.attachTransition(transition);
            transition.setReady(task, true /* ready */);
        }
        chain.collect(task);
        task.setForceHidden(flag, hidden);
        if (transition != null) {
            transitions.requestStartTransition(transition, task, null /* remote */, null /* display */);
        }
        mService.mRootWindowContainer.ensureActivitiesVisible();
        mService.mRootWindowContainer.resumeFocusedTasksTopActivities();
        mService.mChainTracker.end();
    }

    /**
     * An activity start from outside {@code task} (a notification tap, widget,
     * link, or another app) is bringing {@code task} forward. Clear any
     * host-hidden flag before ActivityStarter moves and resumes it, and request
     * host activation even if {@code task} was already Android's focused task
     * while another host window had focus. Under mService.mGlobalLock.
     */
    void beforeStartIntoTask(Task task) {
        if (task == null || !task.isAttached() || task.mTaskId <= 0 || task.mUserId != 0
                || task.getDisplayId() != 0 || !task.isLeafTask()
                || !task.isActivityTypeStandard() || task.realActivity == null) {
            return;
        }
        final int flag = TaskFragment.FLAG_FORCE_HIDDEN_FOR_TASK_ORG;
        if ((task.mForceHiddenFlags & flag) != 0) {
            final TransitionController transitions = mService.getTransitionController();
            transitions.collect(task);
            final ActivityRecord top = task.getTopNonFinishingActivity();
            if (top != null) {
                transitions.collect(top);
            }
            task.setForceHidden(flag, false);
        }
        if (mHostFocused == task) {
            mHostFocused = null;
        }
        mActivationTarget = task;
        mActivationSerial++;
        schedule();
    }

    /** Launch through the real ActivityStarter; retain the exact completed record. */
    String launch(String owner, ComponentName component, int user, Rect bounds) throws Exception {
        if (user != 0 || owner == null || !owner.matches("[A-Za-z0-9_]+(\\.[A-Za-z0-9_]+)+")
                || (component != null && !owner.equals(component.getPackageName()))) {
            throw new IllegalArgumentException("Invalid Droidloom launcher identity");
        }
        Intent intent = new Intent(Intent.ACTION_MAIN).addCategory(Intent.CATEGORY_LAUNCHER);
        intent.setComponent(component != null ? component : launcherActivity(owner, user));
        return launch(intent, owner, user, bounds);
    }

    /**
     * The package's first launcher activity, as PackageManager.getLaunchIntentForPackage
     * picks it. A package-only intent would be resolved as implicit, which accepts only
     * activities that also declare CATEGORY_DEFAULT; ordinary launchers do not.
     */
    private ComponentName launcherActivity(String owner, int user) {
        Intent query = new Intent(Intent.ACTION_MAIN).addCategory(Intent.CATEGORY_LAUNCHER)
                .setPackage(owner);
        final long identity = Binder.clearCallingIdentity();
        final List<ResolveInfo> activities;
        try {
            activities = mService.mContext.getPackageManager()
                    .queryIntentActivitiesAsUser(query, 0, user);
        } finally {
            Binder.restoreCallingIdentity(identity);
        }
        if (activities.isEmpty()) {
            throw new IllegalArgumentException(owner + " has no launcher activity");
        }
        ActivityInfo info = activities.get(0).activityInfo;
        return new ComponentName(info.packageName, info.name);
    }

    /**
     * The task affinity Android reuses a task by for `component`, or null: the
     * activity's, prefixed with its uid as ActivityRecord stores it.
     */
    private String taskAffinity(ComponentName component, int user) {
        if (component == null) return null;
        final long identity = Binder.clearCallingIdentity();
        try {
            final ActivityInfo info = mService.mContext.getPackageManager()
                    .getActivityInfo(component, PackageManager.ComponentInfoFlags.of(0));
            return ActivityRecord.computeTaskAffinity(info.taskAffinity, info.applicationInfo.uid);
        } catch (PackageManager.NameNotFoundException e) {
            return null;
        } finally {
            Binder.restoreCallingIdentity(identity);
        }
    }

    /**
     * A launch that brings back a task the host hid (a minimized window, the app
     * behind on a phone) waits until its activity is visible, and a host-hidden
     * task never is: the host shows it only once the launch publishes it. Show
     * the tasks the launch can bring to the front first, as host focus would.
     * Under mService.mGlobalLock.
     */
    private void showHostHiddenTasks(ComponentName component, String affinity, int user) {
        if (component == null) return;
        final int flag = TaskFragment.FLAG_FORCE_HIDDEN_FOR_TASK_ORG;
        final List<Task> hidden = new ArrayList<>();
        mService.mRootWindowContainer.forAllLeafTasks(task -> {
            if ((task.mForceHiddenFlags & flag) == 0 || task.mUserId != user
                    || task.getDisplayId() != 0 || task.realActivity == null) return;
            if (component.equals(task.realActivity)
                    || (affinity != null && affinity.equals(task.rootAffinity))) {
                hidden.add(task);
            }
        }, true /* traverseTopToBottom */);
        for (Task task : hidden) setHostHidden(task, false);
    }

    /**
     * Opens a link in `owner`, as a browser does. The activity may only pass the
     * link on and finish, as a sign-in's does, so nothing waits for a window:
     * the task observer publishes whatever the app shows.
     */
    void open(String owner, Uri link, int user) {
        Intent intent = new Intent(Intent.ACTION_VIEW, link)
                .addCategory(Intent.CATEGORY_BROWSABLE)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK).setPackage(owner);
        final int uid = Binder.getCallingUid();
        final int pid = Binder.getCallingPid();
        if (uid != Process.ROOT_UID && uid != Process.SYSTEM_UID) {
            throw new SecurityException("Droidloom links require root or system");
        }
        final List<ResolveInfo> activities = mService.mContext.getPackageManager()
                .queryIntentActivitiesAsUser(intent, PackageManager.MATCH_DEFAULT_ONLY, user);
        // The system may start an app's private activities; a web page may not.
        activities.removeIf(activity -> !activity.activityInfo.exported
                || activity.activityInfo.permission != null);
        if (activities.isEmpty()) {
            throw new IllegalArgumentException(owner + " does not open such links");
        }
        ActivityInfo info = activities.get(0).activityInfo;
        intent.setComponent(new ComponentName(info.packageName, info.name));
        ActivityOptions options = ActivityOptions.makeBasic();
        options.setLaunchDisplayId(0);
        options.setLaunchWindowingMode(android.app.WindowConfiguration.WINDOWING_MODE_FREEFORM);
        final String affinity = taskAffinity(intent.getComponent(), user);
        synchronized (mService.mGlobalLock) {
            showHostHiddenTasks(intent.getComponent(), affinity, user);
        }
        int status = mService.getActivityStartController().obtainStarter(intent, "Droidloom link")
                .setCallingPid(pid).setCallingUid(uid)
                .setActivityOptions(options.toBundle(), pid, uid).setUserId(user).execute();
        if (!ActivityManager.isStartResultSuccessful(status)) {
            throw new IllegalStateException("Link start failed: " + status);
        }
    }

    /** Starts `intent` as a new freeform task of `owner` and publishes its window. */
    String launch(Intent intent, String owner, int user, Rect bounds) throws Exception {
        int uid = Binder.getCallingUid();
        int pid = Binder.getCallingPid();
        if (uid != Process.ROOT_UID && uid != Process.SHELL_UID && uid != Process.SYSTEM_UID) {
            throw new SecurityException("Droidloom launch requires root, system or shell");
        }
        intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
        ActivityOptions options = ActivityOptions.makeBasic();
        options.setLaunchDisplayId(0);
        options.setLaunchWindowingMode(android.app.WindowConfiguration.WINDOWING_MODE_FREEFORM);
        if (bounds != null) options.setLaunchBounds(bounds);
        WaitResult result = new WaitResult();
        ActivityRecord[] initial = new ActivityRecord[1];
        final String affinity = taskAffinity(intent.getComponent(), user);
        synchronized (mService.mGlobalLock) {
            showHostHiddenTasks(intent.getComponent(), affinity, user);
            mLaunches.put(result, null);
        }
        final Snapshot task;
        try {
            int status = mService.getActivityStartController().obtainStarter(intent, "Droidloom launch")
                    .setCallingPid(pid).setCallingUid(uid)
                    .setCallingPackage(uid == Process.SHELL_UID ? "com.android.shell" : null)
                    .setActivityOptions(options.toBundle(), pid, uid).setUserId(user)
                    .setWaitResult(result).setOutActivity(initial).execute();
            if (result.timeout || (status != ActivityManager.START_SUCCESS
                    && status != ActivityManager.START_TASK_TO_FRONT
                    && status != ActivityManager.START_DELIVERED_TO_TOP)) {
                throw new IllegalStateException("Activity start failed: " + status);
            }
            synchronized (mService.mGlobalLock) {
                ActivityRecord completed = mLaunches.get(result);
                if (completed == null) completed = initial[0];
                Task selected = completed == null ? null : completed.getTask();
                if (selected == null || selected.mUserId != user || selected.getDisplayId() != 0
                        || !selected.isActivityTypeStandard() || completed.isNoDisplay()
                        || selected.realActivity == null) {
                    throw new IllegalStateException("Launch has no attached application task");
                }
                task = snapshot(selected);
            }
        } finally {
            synchronized (mService.mGlobalLock) { mLaunches.remove(result); }
        }
        FutureTask<long[]> publication = new FutureTask<>(() -> {
            synchronized (mService.mGlobalLock) {
                if (!task.token.isAttached() || task.token.getDisplayId() != task.display
                        || !Long.valueOf(task.incarnation).equals(mIncarnations.get(task.token))) {
                    return null;
                }
            }
            if (!task.publishInput()) return null;
            mInputPublished.put(task.token, task);
            long[] binding = task.publish(true);
            if (binding != null) {
                mPublished.put(task.token, task);
                if (task.focused) mFocused = task.token;
                if (task.activationSerial > mPublishedActivationSerial) {
                    mPublishedActivationSerial = task.activationSerial;
                }
            }
            schedule();
            return binding;
        });
        mWorker.post(publication);
        long[] binding = publication.get(30, TimeUnit.SECONDS);
        if (binding == null) throw new IllegalStateException("Task publication failed");
        return "object=" + binding[0] + " composer_display=" + binding[1]
                + " android_display=" + binding[2] + " task=" + binding[3];
    }
}
