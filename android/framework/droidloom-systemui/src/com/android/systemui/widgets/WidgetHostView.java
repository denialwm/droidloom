/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui.widgets;

import android.appwidget.AppWidgetHostView;
import android.content.Context;
import android.graphics.Rect;
import android.view.ActionMode;
import android.view.View;
import android.view.ViewGroup;
import android.widget.AdapterView;
import android.widget.AnalogClock;
import android.widget.Chronometer;
import android.widget.HorizontalScrollView;
import android.widget.RemoteViews;
import android.widget.ScrollView;
import android.widget.TextClock;
import java.util.ArrayList;
import java.util.List;

/**
 * Widget root view hosted inside a born-laned SurfaceControlViewHost.
 * Neutralizes internal context menus / action modes so Denial owns long-press editing,
 * detects time-sensitive clock/chronometer descendants, and reports scrollable gesture
 * regions in surface-local pixel coordinates.
 */
final class WidgetHostView extends AppWidgetHostView {
    interface Listener {
        void onMetadataChanged(boolean timeSensitive, List<Rect> verticalRegions,
                List<Rect> horizontalRegions);
    }

    private Listener listener;
    private boolean lastTimeSensitive;
    private List<Rect> lastVertical = new ArrayList<>();
    private List<Rect> lastHorizontal = new ArrayList<>();
    private boolean metadataReported;

    WidgetHostView(Context context) {
        super(context);
        setFocusable(false);
        setFocusableInTouchMode(false);
    }

    void setMetadataListener(Listener listener) {
        this.listener = listener;
        this.metadataReported = false;
    }

    @Override
    public boolean showContextMenuForChild(View originalView) {
        return false;
    }

    @Override
    public boolean showContextMenuForChild(View originalView, float x, float y) {
        return false;
    }

    @Override
    public ActionMode startActionModeForChild(View originalView, ActionMode.Callback callback) {
        return null;
    }

    @Override
    public ActionMode startActionModeForChild(View originalView, ActionMode.Callback callback,
            int type) {
        return null;
    }

    @Override
    public void updateAppWidget(RemoteViews remoteViews) {
        super.updateAppWidget(remoteViews);
        post(this::inspectAndReport);
    }

    @Override
    protected void onLayout(boolean changed, int left, int top, int right, int bottom) {
        super.onLayout(changed, left, top, right, bottom);
        inspectAndReport();
    }

    void inspectAndReport() {
        Listener cb = this.listener;
        if (cb == null) return;
        boolean[] timeSensitive = new boolean[] {false};
        List<Rect> vertical = new ArrayList<>();
        List<Rect> horizontal = new ArrayList<>();
        inspectTree(this, 0, 0, timeSensitive, vertical, horizontal);
        if (!metadataReported
                || timeSensitive[0] != lastTimeSensitive
                || !vertical.equals(lastVertical)
                || !horizontal.equals(lastHorizontal)) {
            metadataReported = true;
            lastTimeSensitive = timeSensitive[0];
            lastVertical = vertical;
            lastHorizontal = horizontal;
            cb.onMetadataChanged(timeSensitive[0], vertical, horizontal);
        }
    }

    private static void inspectTree(View view, int offsetX, int offsetY,
            boolean[] timeSensitive, List<Rect> vertical, List<Rect> horizontal) {
        if (view.getVisibility() != View.VISIBLE) return;
        if (view instanceof TextClock || view instanceof Chronometer
                || view instanceof AnalogClock) {
            timeSensitive[0] = true;
        }
        int w = view.getWidth();
        int h = view.getHeight();
        if (w > 0 && h > 0) {
            boolean isVertical = view instanceof AdapterView
                    || view instanceof ScrollView
                    || view.canScrollVertically(1)
                    || view.canScrollVertically(-1);
            boolean isHorizontal = view instanceof HorizontalScrollView
                    || view.canScrollHorizontally(1)
                    || view.canScrollHorizontally(-1);
            if (isVertical) {
                vertical.add(new Rect(offsetX, offsetY, offsetX + w, offsetY + h));
            }
            if (isHorizontal) {
                horizontal.add(new Rect(offsetX, offsetY, offsetX + w, offsetY + h));
            }
        }
        if (view instanceof ViewGroup group) {
            int scrollX = group.getScrollX();
            int scrollY = group.getScrollY();
            for (int i = 0; i < group.getChildCount(); i++) {
                View child = group.getChildAt(i);
                if (child == null) continue;
                int childX = offsetX + child.getLeft() - scrollX;
                int childY = offsetY + child.getTop() - scrollY;
                inspectTree(child, childX, childY, timeSensitive, vertical, horizontal);
            }
        }
    }
}
