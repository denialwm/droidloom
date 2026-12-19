/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui.widgets;

import android.appwidget.AppWidgetManager;
import android.appwidget.AppWidgetProviderInfo;
import android.content.ComponentName;
import android.content.Context;
import android.content.res.Configuration;
import android.graphics.Bitmap;
import android.graphics.Canvas;
import android.graphics.drawable.Drawable;
import android.os.Process;
import android.util.Log;
import android.view.ContextThemeWrapper;
import android.view.LayoutInflater;
import android.view.View;
import android.widget.FrameLayout;
import android.widget.RemoteViews;
import java.io.ByteArrayOutputStream;
import java.util.List;

/**
 * Lazy CPU-only preview renderer for Android AppWidgets.
 * Priority: AppWidgetManager.getWidgetPreview -> previewLayout -> loadPreviewImage -> icon.
 * Never spins up a SurfaceControlViewHost or GPU context.
 */
final class WidgetPreviewRenderer {
    private static final String TAG = "DroidloomWidgets";
    private static final int MAX_DIM = 1024;

    static final class Result {
        final String previewKey;
        final byte[] pngBytes;

        Result(String previewKey, byte[] pngBytes) {
            this.previewKey = previewKey;
            this.pngBytes = pngBytes;
        }
    }

    static Result render(Context hostContext, String kind, int widthPx, int heightPx, int dpi) {
        ComponentName component = WidgetCatalog.parseKind(kind);
        if (component == null) return null;
        int w = Math.max(16, Math.min(widthPx, MAX_DIM));
        int h = Math.max(16, Math.min(heightPx, MAX_DIM));
        int safeDpi = Math.max(120, Math.min(dpi, 960));

        AppWidgetManager awm = hostContext.getSystemService(AppWidgetManager.class);
        if (awm == null) return null;
        AppWidgetProviderInfo info = findProvider(awm, component);
        if (info == null) return null;

        String previewKey = WidgetCatalog.computePreviewKey(hostContext, info, kind);
        Configuration cfg = new Configuration(hostContext.getResources().getConfiguration());
        cfg.densityDpi = safeDpi;
        Context sizedContext = hostContext.createConfigurationContext(cfg);

        // 1. Android 15+ generated RemoteViews preview (if available).
        try {
            if ((info.generatedPreviewCategories
                    & AppWidgetProviderInfo.WIDGET_CATEGORY_HOME_SCREEN) != 0) {
                RemoteViews rv = awm.getWidgetPreview(
                        info.provider, Process.myUserHandle(),
                        AppWidgetProviderInfo.WIDGET_CATEGORY_HOME_SCREEN);
                if (rv != null) {
                    byte[] png = renderRemoteViews(sizedContext, rv, w, h);
                    if (png != null) return new Result(previewKey, png);
                }
            }
        } catch (Throwable error) {
            Log.w(TAG, "Generated preview failed for " + kind, error);
        }

        // 2. Android 12+ XML previewLayout inflated from the provider package.
        if (info.previewLayout != 0) {
            try {
                Context providerCtx = sizedContext.createPackageContext(
                        info.provider.getPackageName(), Context.CONTEXT_RESTRICTED);
                Context providerSized = new ContextThemeWrapper(
                        providerCtx.createConfigurationContext(cfg),
                        android.R.style.Theme_DeviceDefault_DayNight);
                FrameLayout container = new FrameLayout(providerSized);
                View view = LayoutInflater.from(providerSized)
                        .inflate(info.previewLayout, container, false);
                if (view != null) {
                    byte[] png = renderView(view, w, h);
                    if (png != null) return new Result(previewKey, png);
                }
            } catch (Throwable error) {
                Log.w(TAG, "previewLayout inflate failed for " + kind, error);
            }
        }

        // 3. Static previewImage drawable.
        if (info.previewImage != 0) {
            try {
                Drawable drawable = info.loadPreviewImage(sizedContext, safeDpi);
                if (drawable != null) {
                    byte[] png = renderDrawableFit(drawable, w, h);
                    if (png != null) return new Result(previewKey, png);
                }
            } catch (Throwable error) {
                Log.w(TAG, "loadPreviewImage failed for " + kind, error);
            }
        }

        // 4. Fallback to provider/app icon centered inside the preview canvas.
        try {
            Drawable icon = info.loadIcon(sizedContext, safeDpi);
            if (icon == null) {
                icon = hostContext.getPackageManager()
                        .getApplicationIcon(info.provider.getPackageName());
            }
            if (icon != null) {
                byte[] png = renderIconCentered(icon, w, h);
                if (png != null) return new Result(previewKey, png);
            }
        } catch (Throwable error) {
            Log.w(TAG, "Preview icon fallback failed for " + kind, error);
        }

        return null;
    }

    private static AppWidgetProviderInfo findProvider(AppWidgetManager awm, ComponentName target) {
        List<AppWidgetProviderInfo> list =
                awm.getInstalledProvidersForProfile(Process.myUserHandle());
        for (AppWidgetProviderInfo info : list) {
            if (info != null && target.equals(info.provider)) return info;
        }
        return null;
    }

    private static byte[] renderRemoteViews(Context context, RemoteViews rv, int w, int h) {
        FrameLayout parent = new FrameLayout(context);
        View view = rv.apply(context, parent);
        if (view == null) return null;
        return renderView(view, w, h);
    }

    private static byte[] renderView(View view, int w, int h) {
        int wSpec = View.MeasureSpec.makeMeasureSpec(w, View.MeasureSpec.EXACTLY);
        int hSpec = View.MeasureSpec.makeMeasureSpec(h, View.MeasureSpec.EXACTLY);
        view.measure(wSpec, hSpec);
        view.layout(0, 0, w, h);
        Bitmap bmp = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888);
        try {
            Canvas canvas = new Canvas(bmp);
            view.draw(canvas);
            return compressPng(bmp);
        } finally {
            bmp.recycle();
        }
    }

    private static byte[] renderDrawableFit(Drawable drawable, int w, int h) {
        int dw = drawable.getIntrinsicWidth();
        int dh = drawable.getIntrinsicHeight();
        int left = 0;
        int top = 0;
        int right = w;
        int bottom = h;
        if (dw > 0 && dh > 0) {
            float scale = Math.min((float) w / dw, (float) h / dh);
            int rw = Math.max(1, Math.round(dw * scale));
            int rh = Math.max(1, Math.round(dh * scale));
            left = (w - rw) / 2;
            top = (h - rh) / 2;
            right = left + rw;
            bottom = top + rh;
        }
        Bitmap bmp = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888);
        try {
            Canvas canvas = new Canvas(bmp);
            drawable.setBounds(left, top, right, bottom);
            drawable.draw(canvas);
            return compressPng(bmp);
        } finally {
            bmp.recycle();
        }
    }

    private static byte[] renderIconCentered(Drawable icon, int w, int h) {
        int side = Math.max(24, Math.min(Math.min(w, h) / 2, 192));
        int left = (w - side) / 2;
        int top = (h - side) / 2;
        Bitmap bmp = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888);
        try {
            Canvas canvas = new Canvas(bmp);
            icon.setBounds(left, top, left + side, top + side);
            icon.draw(canvas);
            return compressPng(bmp);
        } finally {
            bmp.recycle();
        }
    }

    private static byte[] compressPng(Bitmap bmp) {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        if (!bmp.compress(Bitmap.CompressFormat.PNG, 100, out)) return null;
        return out.toByteArray();
    }

    private WidgetPreviewRenderer() {}
}
