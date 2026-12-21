# Native x86_64 userspace sharing the host kernel and its render node.
TARGET_ARCH := x86_64
TARGET_ARCH_VARIANT := x86_64
TARGET_CPU_VARIANT := generic
TARGET_CPU_ABI := x86_64

# Compile the ARM64 guest libraries while ART and the Android platform stay x86_64.
TARGET_NATIVE_BRIDGE_ARCH := arm64
TARGET_NATIVE_BRIDGE_ARCH_VARIANT := armv8-a
TARGET_NATIVE_BRIDGE_CPU_VARIANT := generic
TARGET_NATIVE_BRIDGE_ABI := arm64-v8a
TARGET_NATIVE_BRIDGE_RELATIVE_PATH := arm64

TARGET_SUPPORTS_32_BIT_APPS := false
TARGET_SUPPORTS_64_BIT_APPS := true
TARGET_SUPPORTS_OMX_SERVICE := false

TARGET_NO_KERNEL := true
TARGET_COPY_OUT_VENDOR := vendor

# These fragments are architecture-independent even though their historical
# source location carries the first ARM64 product name.
DEVICE_MANIFEST_FILE += vendor/droidloom/android/device/droidloom_arm64/manifest.xml
DEVICE_MATRIX_FILE += vendor/droidloom/android/device/droidloom_arm64/compatibility_matrix.xml

BOARD_VENDORIMAGE_FILE_SYSTEM_TYPE := ext4
BOARD_VENDORIMAGE_PARTITION_SIZE := 1073741824
VENDOR_SECURITY_PATCH := 2026-06-05

BOARD_AVB_ENABLE := false

# Minigbm allocates directly through the host DRM driver and hands native
# DMA-BUFs to the Droidloom Composer. The x86_64 development product supports
# both AMD and Intel render nodes; neither Android component receives a DRM
# card/KMS node.
SOONG_CONFIG_NAMESPACES += minigbm
SOONG_CONFIG_minigbm += platform
SOONG_CONFIG_minigbm_platform := droidloom_x86

# Produce Bionic RadeonSI and Iris EGL/GLES drivers, and RADV and ANV Vulkan
# drivers, for the two supported host GPU families. This remains fully native:
# there is no gfxstream, virgl, or software renderer between the Android app
# and the kernel DRM driver. ANV covers Gen9 (Skylake) and newer; Gen8 and
# older Intel GPUs keep OpenGL ES only.
BOARD_MESA3D_USES_MESON_BUILD := true
BOARD_MESA3D_GALLIUM_DRIVERS := radeonsi iris
BOARD_MESA3D_VULKAN_DRIVERS := amd intel
BOARD_MESA3D_BUILD_LIBGBM := true
# Mesa 26 can compile RadeonSI shaders with ACO. Keep the Android vendor image
# independent from an otherwise unused target LLVM runtime; RADV already uses
# ACO by default.
# Mesa's android-strict (on by default) makes RADV report Vulkan 1.1 on
# Android, where Linux gets 1.4, and hides extensions outside Android's list.
# Turnip on the phones has no such cap. Unreal games that need more than 1.1
# then refuse Vulkan and stop ("device does not support Vulkan").
# Mesa's default video codecs leave out H.264 and H.265; the Codec2 service
# decodes those four on RADV's video queue.
BOARD_MESA3D_MESON_ARGS := -Damd-use-llvm=false -Dandroid-strict=false \
    -Dvideo-codecs=h264dec,h265dec,vp9dec,av1dec
