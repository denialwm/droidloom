/*
 * Copyright 2026 Denial OS / Droidloom Contributors
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 */

#pragma once

#include <linux/videodev2.h>

#include <cstdint>
#include <string>
#include <vector>

#include <C2Buffer.h>
#include <C2Config.h>

namespace droidloom::v4l2c2 {

constexpr const char* kDecoderDevicePath = "/dev/droidloom-v4l2-dec";
constexpr const char* kEncoderDevicePath = "/dev/droidloom-v4l2-enc";

#ifndef V4L2_PIX_FMT_AV1
#define V4L2_PIX_FMT_AV1 v4l2_fourcc('A', 'V', '0', '1')
#endif

#ifndef V4L2_PIX_FMT_P010
#define V4L2_PIX_FMT_P010 v4l2_fourcc('P', '0', '1', '0')
#endif

#ifndef V4L2_PIX_FMT_QC08C
#define V4L2_PIX_FMT_QC08C v4l2_fourcc('Q', '0', '8', 'C')
#endif

#ifndef V4L2_PIX_FMT_QC10C
#define V4L2_PIX_FMT_QC10C v4l2_fourcc('Q', '1', '0', 'C')
#endif

struct MmapBuffer {
    uint32_t index = 0;
    void* addr = nullptr;
    size_t length = 0;
    bool queued = false;
};

struct PlaneLayout {
    uint32_t pixelFormat = 0;
    uint32_t width = 0;         // Aligned buffer width
    uint32_t height = 0;        // Aligned buffer height (scanlines)
    uint32_t bytesPerLine = 0;  // Y plane stride in bytes
    uint32_t sizeImage = 0;
    uint32_t cropLeft = 0;
    uint32_t cropTop = 0;
    uint32_t cropWidth = 0;
    uint32_t cropHeight = 0;
};

struct DequeuedBuffer {
    uint32_t index = 0;
    uint32_t bytesUsed = 0;
    uint32_t dataOffset = 0;
    uint32_t flags = 0;
    uint64_t timestampUs = 0;
};

class V4l2Device {
public:
    V4l2Device() = default;
    ~V4l2Device();

    V4l2Device(const V4l2Device&) = delete;
    V4l2Device& operator=(const V4l2Device&) = delete;

    bool open(const char* path);
    void close();
    bool isOpen() const { return mFd >= 0; }
    int fd() const { return mFd; }

    std::vector<uint32_t> enumFormats(uint32_t bufType) const;
    bool supportsFormat(uint32_t bufType, uint32_t fourcc) const;

    bool setFormat(uint32_t bufType, uint32_t pixelFormat, uint32_t width, uint32_t height,
                   uint32_t sizeImage, PlaneLayout* outLayout);
    bool getFormat(uint32_t bufType, PlaneLayout* outLayout) const;

    bool getSelection(uint32_t bufType, uint32_t target, v4l2_rect* outRect) const;
    bool setSelection(uint32_t bufType, uint32_t target, const v4l2_rect& rect);

    bool setControl(uint32_t id, int32_t value);
    bool getControl(uint32_t id, int32_t* outValue) const;
    bool setFrameRate(uint32_t bufType, uint32_t fps);

    bool subscribeEvent(uint32_t eventType);
    bool dequeueEvent(v4l2_event* outEvent);

    bool reqBufsMmap(uint32_t bufType, uint32_t count, std::vector<MmapBuffer>* outBuffers);
    void releaseBufsMmap(uint32_t bufType, std::vector<MmapBuffer>* buffers);

    bool qbuf(uint32_t bufType, uint32_t index, uint32_t bytesUsed, uint64_t timestampUs,
              uint32_t flags = 0);
    // Returns 1 on success, 0 on EAGAIN, -1 on EPIPE (EOS), -2 on other error.
    int dqbuf(uint32_t bufType, DequeuedBuffer* out);

    bool streamOn(uint32_t bufType);
    bool streamOff(uint32_t bufType);

    bool decCmd(uint32_t cmd);
    bool encCmd(uint32_t cmd);

    // Returns revents (>= 0), or -1 on error.
    int pollEvents(short events, int timeoutMs);

private:
    int ioctlRetry(unsigned long request, void* arg) const;
    int mFd = -1;
};

// Probe supported compressed fourccs on a V4L2 M2M device without keeping it open.
std::vector<uint32_t> probeDeviceFormats(const char* path, uint32_t bufType);

// Copy decoded V4L2 NV12 (1-plane, UV at bytesPerLine * alignedHeight) into C2GraphicView.
bool copyNv12ToGraphicView(const uint8_t* src, const PlaneLayout& layout, C2GraphicView* dst);

// Copy decoded V4L2 P010 (1-plane, UV at bytesPerLine * alignedHeight) into C2GraphicView.
bool copyP010ToGraphicView(const uint8_t* src, const PlaneLayout& layout, C2GraphicView* dst);

// Convert C2GraphicView (RGBA/RGBX or YUV420) into V4L2 NV12 (1-plane, UV at bytesPerLine * alignedHeight).
bool convertGraphicViewToNv12(const C2GraphicView& src, uint32_t width, uint32_t height,
                              C2Color::matrix_t matrix, C2Color::range_t range,
                              uint8_t* dst, const PlaneLayout& layout);

// Extract leading Annex-B parameter-set NALUs (H.264 SPS/PPS or HEVC VPS/SPS/PPS).
std::vector<uint8_t> extractAnnexBCsd(const uint8_t* data, size_t size, bool isHevc);

}  // namespace droidloom::v4l2c2
