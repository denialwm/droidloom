/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui.widgets;

import android.appwidget.AppWidgetManager;
import android.appwidget.AppWidgetProviderInfo;
import android.content.ComponentName;
import android.content.Context;
import android.content.pm.ApplicationInfo;
import android.content.pm.PackageInfo;
import android.content.pm.PackageManager;
import android.content.res.Configuration;
import android.graphics.Bitmap;
import android.graphics.Canvas;
import android.graphics.drawable.Drawable;
import android.os.Process;
import android.provider.Settings;
import android.util.Base64;
import android.util.Log;
import java.io.ByteArrayOutputStream;
import java.nio.charset.StandardCharsets;
import java.security.MessageDigest;
import java.util.ArrayList;
import java.util.Comparator;
import java.util.HashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import org.json.JSONObject;

/**
 * Queries installed Android AppWidget providers and encodes catalog entries + bounded PNG app
 * icons without starting any ViewRootImpl or GPU context.
 */
final class WidgetCatalog {
    private static final String TAG = "DroidloomWidgets";
    private static final int ICON_SIZE_PX = 96;
    private static final int FALLBACK_ICON_SIZE_PX = 64;
    private static final int MAX_ICON_PNG_BYTES = 36 * 1024;
    private static final int DEFAULT_DPI_PER_SCALE = 230;

    static final class Snapshot {
        final List<JSONObject> widgets;
        final Map<String, String> iconsBase64;

        Snapshot(List<JSONObject> widgets, Map<String, String> iconsBase64) {
            this.widgets = widgets;
            this.iconsBase64 = iconsBase64;
        }
    }

    /** Formats the opaque Denial widget kind string for a user-0 AppWidgetProviderInfo. */
    static String kindOf(ComponentName provider) {
        return "0:" + provider.flattenToShortString();
    }

    /** Parses a Denial widget kind string ("0:pkg/.Class") back to a ComponentName. */
    static ComponentName parseKind(String kind) {
        if (kind == null || !kind.startsWith("0:")) return null;
        return ComponentName.unflattenFromString(kind.substring(2));
    }

    /** Computes a deterministic [a-z0-9_-] preview cache key folding app version, locale and theme. */
    static String computePreviewKey(Context context, AppWidgetProviderInfo info, String kind) {
        long versionCode = 0;
        try {
            PackageInfo pkg = context.getPackageManager().getPackageInfo(
                    info.provider.getPackageName(), 0);
            versionCode = pkg.getLongVersionCode();
        } catch (Exception ignored) {
        }
        Configuration cfg = context.getResources().getConfiguration();
        boolean night = (cfg.uiMode & Configuration.UI_MODE_NIGHT_MASK)
                == Configuration.UI_MODE_NIGHT_YES;
        Locale locale = cfg.getLocales().isEmpty() ? Locale.ROOT : cfg.getLocales().get(0);
        String themeOverlay = Settings.Secure.getStringForUser(
                context.getContentResolver(),
                Settings.Secure.THEME_CUSTOMIZATION_OVERLAY_PACKAGES, 0);
        String accent = "";
        if (themeOverlay != null && !themeOverlay.isEmpty()) {
            try {
                accent = new JSONObject(themeOverlay).optString(
                        "android.theme.customization.system_palette", "");
            } catch (Exception ignored) {
            }
        }
        String seed = kind + "|" + versionCode + "|" + locale.toLanguageTag()
                + "|" + (night ? "dark" : "light") + "|" + accent
                + "|" + info.previewLayout + "|" + info.previewImage
                + "|" + info.generatedPreviewCategories;
        try {
            MessageDigest md = MessageDigest.getInstance("SHA-256");
            byte[] digest = md.digest(seed.getBytes(StandardCharsets.UTF_8));
            StringBuilder sb = new StringBuilder(32);
            for (int i = 0; i < 16; i++) {
                sb.append(String.format(Locale.ROOT, "%02x", digest[i] & 0xFF));
            }
            return sb.toString();
        } catch (Exception error) {
            return Integer.toHexString(seed.hashCode());
        }
    }

    static Snapshot collect(Context context, double dpiPerScale) {
        double scaleRatio = (dpiPerScale > 0.0 ? dpiPerScale : DEFAULT_DPI_PER_SCALE) / 160.0;
        float sysDensity = context.getResources().getDisplayMetrics().density;
        if (sysDensity <= 0f) sysDensity = 1f;

        AppWidgetManager awm = context.getSystemService(AppWidgetManager.class);
        PackageManager pm = context.getPackageManager();
        List<AppWidgetProviderInfo> providers = awm == null
                ? new ArrayList<>()
                : new ArrayList<>(awm.getInstalledProvidersForProfile(Process.myUserHandle()));
        providers.sort(Comparator.comparing(
                p -> p.provider == null ? "" : p.provider.flattenToShortString()));

        List<JSONObject> widgets = new ArrayList<>();
        Map<String, String> icons = new HashMap<>();

        for (AppWidgetProviderInfo info : providers) {
            if (info == null || info.provider == null) continue;
            String pkg = info.provider.getPackageName();
            String kind = kindOf(info.provider);
            if (kind.getBytes(StandardCharsets.UTF_8).length > 256) continue;

            String appName = pkg;
            try {
                ApplicationInfo ai = pm.getApplicationInfo(pkg, 0);
                CharSequence cs = pm.getApplicationLabel(ai);
                if (cs != null && cs.length() > 0) appName = cs.toString();
            } catch (Exception ignored) {
            }

            String label = "";
            try {
                label = info.loadLabel(pm);
            } catch (Exception ignored) {
            }
            if (label == null || label.isEmpty()) label = appName;

            String description = "";
            try {
                CharSequence desc = info.loadDescription(context);
                if (desc != null) description = desc.toString();
            } catch (Exception ignored) {
            }

            boolean hiddenByFeature =
                    (info.widgetFeatures & AppWidgetProviderInfo.WIDGET_FEATURE_HIDE_FROM_PICKER) != 0;
            boolean homeCategory =
                    (info.widgetCategory & AppWidgetProviderInfo.WIDGET_CATEGORY_HOME_SCREEN) != 0;
            boolean inPicker = !hiddenByFeature && homeCategory;

            int defaultW = pxToLogical(info.minWidth, sysDensity, scaleRatio, 160);
            int defaultH = pxToLogical(info.minHeight, sysDensity, scaleRatio, 120);
            int minW = info.minResizeWidth > 0
                    ? pxToLogical(info.minResizeWidth, sysDensity, scaleRatio, defaultW)
                    : defaultW;
            int minH = info.minResizeHeight > 0
                    ? pxToLogical(info.minResizeHeight, sysDensity, scaleRatio, defaultH)
                    : defaultH;
            if (minW > defaultW) minW = defaultW;
            if (minH > defaultH) minH = defaultH;

            int maxW = info.maxResizeWidth > 0
                    ? pxToLogical(info.maxResizeWidth, sysDensity, scaleRatio, 0) : 0;
            int maxH = info.maxResizeHeight > 0
                    ? pxToLogical(info.maxResizeHeight, sysDensity, scaleRatio, 0) : 0;

            int resizeAxes = 0;
            if ((info.resizeMode & AppWidgetProviderInfo.RESIZE_HORIZONTAL) != 0) resizeAxes |= 1;
            if ((info.resizeMode & AppWidgetProviderInfo.RESIZE_VERTICAL) != 0) resizeAxes |= 2;

            boolean hasConfigure = info.configure != null;
            boolean configOptional =
                    (info.widgetFeatures & AppWidgetProviderInfo.WIDGET_FEATURE_CONFIGURATION_OPTIONAL) != 0;
            boolean reconfigurable = hasConfigure
                    && (info.widgetFeatures & AppWidgetProviderInfo.WIDGET_FEATURE_RECONFIGURABLE) != 0;
            boolean needsSetup = hasConfigure && !configOptional;

            if (!icons.containsKey(pkg)) {
                String encoded = renderAppIconBase64(pm, pkg);
                if (encoded != null) {
                    icons.put(pkg, encoded);
                }
            }

            try {
                JSONObject obj = new JSONObject();
                obj.put("kind", kind);
                obj.put("app_id", pkg);
                obj.put("app_name", appName);
                obj.put("label", label);
                obj.put("description", description);
                obj.put("has_icon", icons.containsKey(pkg));
                obj.put("in_picker", inPicker);
                obj.put("default_width", defaultW);
                obj.put("default_height", defaultH);
                obj.put("min_width", minW);
                obj.put("min_height", minH);
                obj.put("max_width", maxW);
                obj.put("max_height", maxH);
                obj.put("target_cols", Math.max(0, info.targetCellWidth));
                obj.put("target_rows", Math.max(0, info.targetCellHeight));
                obj.put("resize_axes", resizeAxes);
                obj.put("needs_setup", needsSetup);
                obj.put("reconfigurable", reconfigurable);
                obj.put("preview_key", computePreviewKey(context, info, kind));
                widgets.add(obj);
            } catch (Exception error) {
                Log.w(TAG, "Skipping widget catalog entry for " + kind, error);
            }
        }
        return new Snapshot(widgets, icons);
    }

    private static int pxToLogical(int androidPx, float sysDensity, double scaleRatio, int fallback) {
        if (androidPx <= 0) return fallback;
        double dp = androidPx / (double) sysDensity;
        return Math.max(32, (int) Math.round(dp * scaleRatio));
    }

    private static String renderAppIconBase64(PackageManager pm, String pkg) {
        try {
            Drawable drawable = pm.getApplicationIcon(pkg);
            byte[] png = encodeDrawablePng(drawable, ICON_SIZE_PX);
            if (png != null && png.length > MAX_ICON_PNG_BYTES) {
                png = encodeDrawablePng(drawable, FALLBACK_ICON_SIZE_PX);
            }
            if (png == null || png.length > MAX_ICON_PNG_BYTES) return null;
            return Base64.encodeToString(png, Base64.NO_WRAP);
        } catch (Exception ignored) {
            return null;
        }
    }

    static byte[] encodeDrawablePng(Drawable drawable, int sizePx) {
        if (drawable == null || sizePx <= 0) return null;
        Bitmap bmp = Bitmap.createBitmap(sizePx, sizePx, Bitmap.Config.ARGB_8888);
        try {
            Canvas canvas = new Canvas(bmp);
            drawable.setBounds(0, 0, sizePx, sizePx);
            drawable.draw(canvas);
            ByteArrayOutputStream out = new ByteArrayOutputStream();
            if (!bmp.compress(Bitmap.CompressFormat.PNG, 100, out)) return null;
            return out.toByteArray();
        } finally {
            bmp.recycle();
        }
    }

    private WidgetCatalog() {}
}
